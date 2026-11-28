use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use audio_stream_protocol::{
    AudioPacket, CHANNELS, ControlMessage, PROTOCOL_VERSION, SAMPLE_RATE, SampleFormat, StreamInfo,
};
use audio_stream_transport::{
    CONTROL_TIMEOUT, ControlReader, ControlWriter, DatagramSender, TransportError,
};
use bytes::Bytes;
use quinn::Connection;
use tokio::{sync::broadcast, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::audio::PcmBlock;

use super::silence::SilenceDetector;

/// Bounded shared-capture queue between the WASAPI thread and fan-out thread.
/// Four 10 ms blocks absorb multi-block WASAPI wake-ups and OS scheduling
/// jitter without letting latency grow unbounded.
pub const FRAME_QUEUE_CAPACITY: usize = 4;

pub use crate::audio::transmission::AudioTransmissionGate;

#[derive(Default)]
pub struct StreamCounters {
    pub packets_sent: AtomicU64,
    pub packets_dropped: AtomicU64,
    pub blocks_skipped: AtomicU64,
}

pub struct Handshake {
    pub writer: ControlWriter,
    pub reader: ControlReader,
    pub frame_duration_ms: u8,
    pub reconnect_token: [u8; 16],
    pub attempt: u64,
}

pub async fn perform_handshake(connection: &Connection) -> anyhow::Result<Handshake> {
    let (send, recv) = connection
        .accept_bi()
        .await
        .context("client did not open a control stream")?;
    let mut writer = ControlWriter::new(send);
    let mut reader = ControlReader::new(recv);
    let hello = reader
        .receive()
        .await
        .context("failed to read client hello")?;

    match hello {
        ControlMessage::Hello { protocol_version } if protocol_version == PROTOCOL_VERSION => {}
        ControlMessage::Hello { protocol_version } => {
            anyhow::bail!("unsupported client protocol version {protocol_version}");
        }
        other => anyhow::bail!("expected Hello from client, got {other:?}"),
    }

    writer
        .send(&ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await
        .context("failed to send server hello")?;
    let ControlMessage::ReceiverSession {
        reconnect_token,
        attempt,
    } = reader.receive().await?
    else {
        anyhow::bail!("expected receiver session identity");
    };
    let datagrams = DatagramSender::new(connection.clone())
        .context("client does not support QUIC datagrams")?;
    let frame_duration_ms = choose_packet_duration_ms(datagrams.max_payload_len())?;
    Ok(Handshake {
        writer,
        reader,
        frame_duration_ms,
        reconnect_token,
        attempt,
    })
}

pub async fn start_stream(writer: &mut ControlWriter, frame_duration_ms: u8) -> anyhow::Result<()> {
    writer
        .send(&ControlMessage::StreamInfo(StreamInfo {
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
            sample_format: SampleFormat::I16Le,
            frame_duration_ms,
        }))
        .await
        .context("failed to send stream information")?;
    writer
        .send(&ControlMessage::Start)
        .await
        .context("failed to send start message")?;

    Ok(())
}

pub struct ReceiverOutput {
    pub controls: tokio::sync::mpsc::Sender<ControlMessage>,
    pub playback: Arc<AtomicBool>,
}

/// Sends shared capture blocks to one receiver.
///
/// Every receiver runs its own sender task with its own packetizer, sequence
/// counter and counters, so a congested phone only loses its own audio. Capture
/// blocks arrive as shared `Arc`s; a receiver that falls behind gets `Lagged`
/// and drops the blocks it missed instead of slowing the other receivers.
pub async fn send_datagrams(
    connection: Connection,
    mut frames: broadcast::Receiver<Arc<PcmBlock>>,
    frame_duration_ms: u8,
    stop: CancellationToken,
    counters: Arc<StreamCounters>,
    transmission: AudioTransmissionGate,
    output: ReceiverOutput,
) -> Result<(), TransportError> {
    let ReceiverOutput {
        controls: outbound,
        playback,
    } = output;
    let sender = DatagramSender::new(connection)?;
    let mut packetizer = Packetizer::new(frame_duration_ms);
    let mut silence = SilenceDetector::new();
    let poll = Duration::from_millis(100);
    let mut last_capture = Instant::now();

    loop {
        if stop.is_cancelled() {
            break Ok(());
        }
        if !transmission.is_enabled() {
            let (_, became_idle) = silence.update(0, true, false);
            packetizer.pending_tail = None;
            if became_idle
                && !report_audio_state(&outbound, &stop, false, packetizer.sequence).await
            {
                break Ok(());
            }
            tokio::select! {
                () = stop.cancelled() => break Ok(()),
                () = transmission.wait_until_enabled_async() => last_capture = Instant::now(),
            }
            continue;
        }

        let frame = tokio::select! {
            () = stop.cancelled() => break Ok(()),
            frame = tokio::time::timeout(poll, frames.recv()) => frame,
        };
        match frame {
            Ok(Ok(block)) => {
                last_capture = Instant::now();
                let allowed = playback.load(Ordering::Acquire);
                let (send, changed) = silence.update(
                    block.timestamp,
                    block.samples.iter().all(|&sample| sample == 0),
                    transmission.is_enabled() && allowed,
                );
                if changed {
                    if !send {
                        packetizer.pending_tail = None;
                    }
                    if !report_audio_state(&outbound, &stop, send, packetizer.sequence).await {
                        break Ok(());
                    }
                }
                if !send {
                    continue;
                }
                let block = Arc::try_unwrap(block).unwrap_or_else(|shared| PcmBlock {
                    timestamp: shared.timestamp,
                    samples: shared.samples,
                });
                match packetizer.send_block(&sender, block, &counters, &transmission) {
                    Ok(()) => {}
                    Err(error) => break Err(error),
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                counters
                    .blocks_skipped
                    .fetch_add(skipped, Ordering::Relaxed);
                packetizer.pending_tail = None;
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => break Ok(()),
            Err(_)
                if transmission.is_enabled()
                    && last_capture.elapsed() >= Duration::from_secs(2) =>
            {
                warn!("shared capture stopped publishing audio");
                break Ok(());
            }
            Err(_) => {}
        }
    }
}

async fn report_audio_state(
    outbound: &tokio::sync::mpsc::Sender<ControlMessage>,
    stop: &CancellationToken,
    sending: bool,
    next_sequence: u32,
) -> bool {
    let message = if sending {
        ControlMessage::AudioResumed { next_sequence }
    } else {
        ControlMessage::AudioIdle { next_sequence }
    };
    tokio::select! {
        () = stop.cancelled() => false,
        result = outbound.send(message) => result.is_ok(),
    }
}

/// Chooses the largest whole-millisecond packet duration that QUIC has actually
/// advertised for this connection. This avoids guessing an Ethernet MTU and
/// avoids IP fragmentation. A normal LAN path uses 10 ms; constrained paths use
/// 5 ms or smaller packet splits with the same PCM stream.
pub fn choose_packet_duration_ms(max_payload_bytes: usize) -> anyhow::Result<u8> {
    for duration_ms in [10_u8, 5, 4, 2, 1] {
        let bytes = samples_per_packet(duration_ms)
            .checked_mul(std::mem::size_of::<i16>())
            .context("audio packet size overflow")?;
        if bytes <= max_payload_bytes {
            return Ok(duration_ms);
        }
    }
    anyhow::bail!(
        "QUIC only permits {max_payload_bytes} bytes of audio payload; at least {} bytes are required for 1 ms stereo PCM",
        samples_per_packet(1) * std::mem::size_of::<i16>()
    )
}

const FOUR_MS_PACKET_SAMPLES: usize = samples_per_packet(4);
const FOUR_MS_TAIL_SAMPLES: usize = PcmBlock::SAMPLE_COUNT % FOUR_MS_PACKET_SAMPLES;

struct Packetizer {
    sequence: u32,
    frame_duration_ms: u8,
    samples_per_packet: usize,
    pending_tail: Option<PendingTail>,
}

struct PendingTail {
    timestamp: u64,
    samples: [i16; FOUR_MS_TAIL_SAMPLES],
}

impl Packetizer {
    fn new(frame_duration_ms: u8) -> Self {
        Self {
            sequence: 0,
            frame_duration_ms,
            samples_per_packet: samples_per_packet(frame_duration_ms),
            pending_tail: None,
        }
    }

    fn send_block(
        &mut self,
        sender: &DatagramSender,
        block: PcmBlock,
        counters: &StreamCounters,
        transmission: &AudioTransmissionGate,
    ) -> Result<(), TransportError> {
        if !transmission.is_enabled() {
            return Ok(());
        }

        let mut sequence = self.sequence;
        let mut send_error = None;
        self.for_each_packet(block, |timestamp, samples| {
            if !transmission.is_enabled() {
                return false;
            }
            let mut payload = Vec::with_capacity(std::mem::size_of_val(samples));
            for sample in samples {
                payload.extend_from_slice(&sample.to_le_bytes());
            }
            let packet = AudioPacket::new(sequence, timestamp, Bytes::from(payload));
            sequence = sequence.wrapping_add(1);

            match sender.send(&packet) {
                Ok(()) => {
                    counters.packets_sent.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(error) => {
                    counters.packets_dropped.fetch_add(1, Ordering::Relaxed);
                    send_error = Some(error);
                    false
                }
            }
        });

        self.sequence = sequence;
        match send_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn for_each_packet<F>(&mut self, block: PcmBlock, mut callback: F)
    where
        F: FnMut(u64, &[i16]) -> bool,
    {
        if self.frame_duration_ms == 4 {
            self.for_each_four_ms_packet(block, callback);
            return;
        }

        for (index, samples) in block.samples.chunks(self.samples_per_packet).enumerate() {
            let timestamp =
                block.timestamp + (index * self.samples_per_packet / CHANNELS as usize) as u64;
            if !callback(timestamp, samples) {
                break;
            }
        }
    }

    fn for_each_four_ms_packet<F>(&mut self, block: PcmBlock, mut callback: F)
    where
        F: FnMut(u64, &[i16]) -> bool,
    {
        let mut offset = 0;
        if let Some(tail) = self.pending_tail.take() {
            let expected_timestamp = tail
                .timestamp
                .wrapping_add((FOUR_MS_TAIL_SAMPLES / CHANNELS as usize) as u64);
            if block.timestamp == expected_timestamp {
                let mut samples = [0_i16; FOUR_MS_PACKET_SAMPLES];
                samples[..FOUR_MS_TAIL_SAMPLES].copy_from_slice(&tail.samples);
                samples[FOUR_MS_TAIL_SAMPLES..].copy_from_slice(
                    &block.samples[..FOUR_MS_PACKET_SAMPLES - FOUR_MS_TAIL_SAMPLES],
                );
                if !callback(tail.timestamp, &samples) {
                    return;
                }
                offset = FOUR_MS_PACKET_SAMPLES - FOUR_MS_TAIL_SAMPLES;
            }
        }

        while offset + FOUR_MS_PACKET_SAMPLES <= block.samples.len() {
            let timestamp = block.timestamp + (offset / CHANNELS as usize) as u64;
            if !callback(
                timestamp,
                &block.samples[offset..offset + FOUR_MS_PACKET_SAMPLES],
            ) {
                return;
            }
            offset += FOUR_MS_PACKET_SAMPLES;
        }

        let remaining = block.samples.len() - offset;
        if remaining == 0 {
            return;
        }
        debug_assert_eq!(remaining, FOUR_MS_TAIL_SAMPLES);
        let mut samples = [0_i16; FOUR_MS_TAIL_SAMPLES];
        samples.copy_from_slice(&block.samples[offset..]);
        self.pending_tail = Some(PendingTail {
            timestamp: block.timestamp + (offset / CHANNELS as usize) as u64,
            samples,
        });
    }
}

const fn samples_per_packet(frame_duration_ms: u8) -> usize {
    (SAMPLE_RATE as usize * frame_duration_ms as usize / 1_000) * CHANNELS as usize
}

pub async fn process_control_messages(
    reader: &mut ControlReader,
    writer: &mut ControlWriter,
    connection: &Connection,
    stop: &CancellationToken,
    mut outbound: tokio::sync::mpsc::Receiver<ControlMessage>,
    registry: &crate::application::registry::ReceiverRegistry,
    receiver_id: u64,
) {
    let mut query_tick = tokio::time::interval(Duration::from_secs(1));
    query_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut probes = DeviceProbes::new(Instant::now());
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = connection.closed() => break,
            () = tokio::time::sleep_until(probes.deadline) => {
                warn!(receiver_id, "device status probe timed out");
                break;
            }
            _ = query_tick.tick() => {
                match registry.request(receiver_id, None) {
                    Ok(request_id) => probes.sent(request_id),
                    Err(error) => warn!(%error, "failed to queue device status query"),
                }
            }
            message = outbound.recv() => {
                let Some(message) = message else { break };
                let result = tokio::select! {
                    () = stop.cancelled() => break,
                    result = writer.send(&message) => result,
                };
                if let Err(error) = result {
                    warn!(%error, "failed to send a server control message");
                    break;
                }
            }
            message = reader.receive() => match message {
                Ok(ControlMessage::Stop) => {
                    debug!("client requested stream stop");
                    break;
                }
                Ok(ControlMessage::DeviceStatus(status)) => {
                    probes.received(status.request_id, Instant::now());
                    registry.update_device(receiver_id, status);
                }
                Ok(ControlMessage::ToneState { request_id, playing, failed }) => registry.update_tone(receiver_id, request_id, playing, failed),
                Ok(message) => debug!(?message, "ignoring unexpected client control message"),
                Err(error) => {
                    debug!(%error, "control stream closed");
                    break;
                }
            },
        }
    }
}

struct DeviceProbes {
    pending: VecDeque<u32>,
    deadline: Instant,
}

impl DeviceProbes {
    fn new(now: Instant) -> Self {
        Self {
            pending: VecDeque::new(),
            deadline: now + CONTROL_TIMEOUT,
        }
    }

    fn sent(&mut self, id: u32) {
        if self.pending.len() >= 16 {
            self.pending.pop_front();
        }
        self.pending.push_back(id);
    }

    fn received(&mut self, id: u32, now: Instant) {
        if let Some(index) = self.pending.iter().position(|&pending| pending == id) {
            self.pending.drain(..=index);
            self.deadline = now + CONTROL_TIMEOUT;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_current_probe_reply_extends_control_liveness() {
        let start = Instant::now();
        let now = start + Duration::from_secs(2);
        let mut probes = DeviceProbes::new(start);
        probes.sent(4);
        probes.sent(5);
        probes.received(0, now);
        assert_eq!(probes.deadline, start + CONTROL_TIMEOUT);
        probes.received(5, now);
        assert_eq!(probes.deadline, now + CONTROL_TIMEOUT);
        probes.received(4, now + Duration::from_secs(1));
        assert_eq!(probes.deadline, now + CONTROL_TIMEOUT);
    }

    #[test]
    fn audio_transmission_gate_is_shared_between_clones() {
        let gate = AudioTransmissionGate::enabled();
        let worker_gate = gate.clone();
        assert!(worker_gate.is_enabled());

        gate.set_enabled(false);
        assert!(!worker_gate.is_enabled());

        worker_gate.set_enabled(true);
        assert!(gate.is_enabled());
    }

    #[test]
    fn datagram_size_selects_safe_packet_duration() {
        assert_eq!(choose_packet_duration_ms(1_920).unwrap(), 10);
        assert_eq!(choose_packet_duration_ms(960).unwrap(), 5);
        assert_eq!(choose_packet_duration_ms(384).unwrap(), 2);
        assert!(choose_packet_duration_ms(100).is_err());
    }

    fn block(timestamp: u64) -> PcmBlock {
        PcmBlock {
            timestamp,
            samples: [0; PcmBlock::SAMPLE_COUNT],
        }
    }

    fn packet_shapes(packetizer: &mut Packetizer, block: PcmBlock) -> Vec<(u64, usize)> {
        let mut packets = Vec::new();
        packetizer.for_each_packet(block, |timestamp, samples| {
            packets.push((timestamp, samples.len()));
            true
        });
        packets
    }

    #[test]
    fn four_ms_packetizer_carries_contiguous_tail_without_short_packets() {
        let mut packetizer = Packetizer::new(4);
        assert_eq!(
            packet_shapes(&mut packetizer, block(0)),
            vec![(0, FOUR_MS_PACKET_SAMPLES), (192, FOUR_MS_PACKET_SAMPLES)]
        );
        assert_eq!(
            packet_shapes(&mut packetizer, block(480)),
            vec![
                (384, FOUR_MS_PACKET_SAMPLES),
                (576, FOUR_MS_PACKET_SAMPLES),
                (768, FOUR_MS_PACKET_SAMPLES)
            ]
        );
    }

    #[test]
    fn four_ms_packetizer_discards_tail_after_capture_gap() {
        let mut packetizer = Packetizer::new(4);
        let _ = packet_shapes(&mut packetizer, block(0));
        assert_eq!(
            packet_shapes(&mut packetizer, block(960)),
            vec![
                (960, FOUR_MS_PACKET_SAMPLES),
                (1152, FOUR_MS_PACKET_SAMPLES)
            ]
        );
        assert_eq!(
            packet_shapes(&mut packetizer, block(1440)),
            vec![
                (1344, FOUR_MS_PACKET_SAMPLES),
                (1536, FOUR_MS_PACKET_SAMPLES),
                (1728, FOUR_MS_PACKET_SAMPLES)
            ]
        );
    }
}
