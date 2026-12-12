use std::{future::pending, net::SocketAddr, sync::Arc, time::Duration};

use audio_stream_protocol::{ControlMessage, PROTOCOL_VERSION, StreamInfo};
use audio_stream_transport::{
    CONTROL_TIMEOUT, ControlReader, ControlWriter, DatagramReceiver, make_pinned_client_config,
};
use quinn::{Connection, Endpoint, VarInt};
use tokio::time::{Instant, timeout};

use crate::{
    error::ClientError,
    media_state::{MediaState, PacketAction},
    receiver::ReceiverPipeline,
    state::{ClientState, PlaybackSession, SharedState},
};

/// Delay before the first reconnection attempt after a session ends.
const RETRY_INITIAL_DELAY: Duration = Duration::from_secs(1);
/// Upper bound for the exponential backoff between reconnection attempts.
const RETRY_MAX_DELAY: Duration = Duration::from_secs(10);

/// Runs one QUIC session and retries forever with an exponential backoff so a
/// restarting server or recovering network is picked up without manual reconnect.
pub async fn run_session(
    address: SocketAddr,
    fingerprint: [u8; 32],
    reconnect_token: [u8; 16],
    state: Arc<SharedState>,
) {
    let mut retry_attempt = 0_u32;
    for attempt in 0..=u64::MAX {
        let hello = ControlMessage::ReceiverSession {
            reconnect_token,
            attempt,
        };
        let result = run_session_inner(address, fingerprint, &hello, state.clone()).await;
        if state.state() == ClientState::Connected {
            retry_attempt = 0;
        }
        // A session that ended cleanly means the server was reachable moments
        // ago; restart the backoff so a briefly offline server is caught fast.
        match result {
            Ok(()) => {
                retry_attempt = 0;
                // A remote close is still a reconnecting state. Publish it before
                // the backoff so Android can release live-playback resources.
                state.set(ClientState::Connecting);
            }
            Err(error) => state.set_error(&error),
        }
        tokio::time::sleep(retry_delay(retry_attempt)).await;
        retry_attempt = retry_attempt.saturating_add(1);
        state.set(ClientState::Connecting);
    }
}

/// Exponential backoff starting at 1 s, doubling per failed attempt, capped
/// at 10 s.
fn retry_delay(attempt: u32) -> Duration {
    RETRY_INITIAL_DELAY
        .checked_mul(1_u32 << attempt.min(4))
        .unwrap_or(RETRY_MAX_DELAY)
        .min(RETRY_MAX_DELAY)
}

async fn run_session_inner(
    address: SocketAddr,
    fingerprint: [u8; 32],
    hello: &ControlMessage,
    state: Arc<SharedState>,
) -> Result<(), ClientError> {
    let mut endpoint = Endpoint::client(SocketAddr::from(([0, 0, 0, 0], 0)))?;
    endpoint.set_default_client_config(make_pinned_client_config(fingerprint)?);
    let connecting = endpoint
        .connect(address, "soundwave.local")
        .map_err(|error| {
            ClientError::Runtime(format!("could not start QUIC connection: {error}"))
        })?;
    let connection = timeout(CONTROL_TIMEOUT, connecting)
        .await
        .map_err(|_| audio_stream_transport::TransportError::ControlTimeout)?
        .map_err(|error| ClientError::Runtime(error.to_string()))?;

    let result = connected_loop(&connection, hello, state).await;
    connection.close(VarInt::from_u32(0), b"android disconnected");
    endpoint.close(VarInt::from_u32(0), b"android disconnected");
    result
}

async fn connected_loop(
    connection: &Connection,
    hello: &ControlMessage,
    state: Arc<SharedState>,
) -> Result<(), ClientError> {
    let (mut writer, mut reader, stream) = timeout(CONTROL_TIMEOUT, handshake(connection, hello))
        .await
        .map_err(|_| audio_stream_transport::TransportError::ControlTimeout)??;
    let playback = Arc::new(PlaybackSession::new());
    let mut pipeline = ReceiverPipeline::new(stream, playback.ring.clone(), state.clone())?;
    let datagrams = DatagramReceiver::new(connection.clone())?;
    let now = Instant::now();
    let mut media = MediaState::new(now);
    let control_timeout = tokio::time::sleep_until(now + CONTROL_TIMEOUT);
    let media_timeout = tokio::time::sleep_until(media.media_deadline.unwrap());
    let closed = connection.closed();
    let report_ready = playback.device.report_ready.notified();
    tokio::pin!(control_timeout, media_timeout, closed, report_ready);
    state.begin_playback(playback.clone());

    let mut device_tick = tokio::time::interval(Duration::from_millis(250));
    device_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tone_was_active = false;
    loop {
        tokio::select! {
            _ = device_tick.tick() => {
                state.set_rtt_ms(
                    u64::try_from(connection.rtt().as_millis()).unwrap_or(u64::MAX),
                );
                let active = playback.device.tone_active();
                if active != tone_was_active {
                    tone_was_active = active;
                    state.notify_changed();
                }
            }
            () = &mut report_ready => {
                report_ready.set(playback.device.report_ready.notified());
                while let Some(report) = playback.device.take_report() {
                    writer.send(&report).await?;
                }
            }
            _ = &mut closed => return Ok(()),
            () = &mut control_timeout => {
                return Err(audio_stream_transport::TransportError::ControlTimeout.into());
            }
            () = &mut media_timeout, if media.media_deadline.is_some() => {
                let deadline = media.media_deadline.unwrap();
                if deadline <= Instant::now() {
                    return Err(ClientError::Runtime("audio datagrams stopped arriving".into()));
                }
                media_timeout.as_mut().reset(deadline);
            }
            () = wait_until(media.idle_deadline) => {
                media.idle_deadline = None;
                playback.ring.clear();
                state.set_audio_active(&playback, false);
            }
            packet = datagrams.receive() => {
                let packet = packet?;
                if !pipeline.accepts(&packet) {
                    continue;
                }
                match media.packet(packet.sequence, Instant::now()) {
                    PacketAction::Ignore => continue,
                    PacketAction::Play => {}
                    PacketAction::Resume(boundary) => pipeline.resume(boundary),
                }
                pipeline.handle_packet(packet);
                if !media.has_idle_boundary() {
                    state.set_audio_active(&playback, true);
                }
            }
            message = reader.receive() => {
                control_timeout.as_mut().reset(Instant::now() + CONTROL_TIMEOUT);
                match message? {
                    ControlMessage::Stop => return Ok(()),
                    ControlMessage::AudioIdle { next_sequence } => media.idle(next_sequence, Instant::now()),
                    ControlMessage::AudioResumed { next_sequence } => media.resumed(next_sequence, Instant::now()),
                    ControlMessage::QueryDevice { request_id } => {
                        if !playback.device.enqueue(request_id, None) {
                            return Err(ClientError::Runtime("device command queue full".to_owned()));
                        }
                        state.notify_changed();
                    }
                    ControlMessage::SetVolume { request_id, index, purpose } => {
                        use audio_stream_protocol::VolumePurpose;
                        let operation = match purpose { VolumePurpose::User => 2, VolumePurpose::Calibration => 6, VolumePurpose::RestoreSpeaker => 7 };
                        let queued = playback.device.enqueue_operation(request_id, operation, index);
                        if !queued {
                            return Err(ClientError::Runtime("device command queue full".to_owned()));
                        }
                        state.notify_changed();
                    }
                    ControlMessage::CalibrationSession { request_id, action } => {
                        use audio_stream_protocol::CalibrationAction;
                        let (operation, value) = match action { CalibrationAction::Begin => (3, 0), CalibrationAction::Cancel => (4, 0), CalibrationAction::Commit { index } => (5, index) };
                        if action != CalibrationAction::Begin { playback.device.set_tone(false); }
                        if !playback.device.enqueue_operation(request_id, operation, value) {
                            return Err(ClientError::Runtime("device command queue full".into()));
                        }
                        state.notify_changed();
                    }
                    ControlMessage::CalibrationTone { request_id, enabled } => {
                        playback.ring.clear();
                        playback.device.request_tone(request_id, enabled);
                        state.notify_changed();
                    }
                    ControlMessage::AdjustVolume { steps } => {
                        playback.add_volume_adjustment(steps);
                        state.notify_changed();
                    }
                    unexpected => return Err(ClientError::Runtime(format!("unexpected control message: {unexpected:?}"))),
                }
            }
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        pending().await
    }
}

async fn handshake(
    connection: &Connection,
    hello: &ControlMessage,
) -> Result<(ControlWriter, ControlReader, StreamInfo), ClientError> {
    let (send, recv) = connection
        .open_bi()
        .await
        .map_err(|error| ClientError::Runtime(error.to_string()))?;
    let mut writer = ControlWriter::new(send);
    let mut reader = ControlReader::new(recv);
    writer
        .send(&ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await?;
    expect_hello(&mut reader).await?;
    writer.send(hello).await?;
    let stream = expect_stream_info(&mut reader).await?;
    expect_start(&mut reader).await?;
    Ok((writer, reader, stream))
}

async fn expect_hello(reader: &mut ControlReader) -> Result<(), ClientError> {
    match reader.receive().await? {
        ControlMessage::Hello { protocol_version } if protocol_version == PROTOCOL_VERSION => {
            Ok(())
        }
        ControlMessage::Hello { protocol_version } => Err(ClientError::Runtime(format!(
            "server uses unsupported protocol version {protocol_version}"
        ))),
        message => Err(ClientError::Runtime(format!(
            "expected server Hello, got {message:?}"
        ))),
    }
}

async fn expect_stream_info(reader: &mut ControlReader) -> Result<StreamInfo, ClientError> {
    match reader.receive().await? {
        ControlMessage::StreamInfo(stream) => Ok(stream),
        message => Err(ClientError::Runtime(format!(
            "expected StreamInfo, got {message:?}"
        ))),
    }
}

async fn expect_start(reader: &mut ControlReader) -> Result<(), ClientError> {
    match reader.receive().await? {
        ControlMessage::Start => Ok(()),
        message => Err(ClientError::Runtime(format!(
            "expected Start, got {message:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use audio_stream_protocol::{SampleFormat, StreamInfo};
    use audio_stream_transport::{DatagramSender, make_server_config};
    use quinn::Endpoint;

    use super::*;

    #[test]
    fn retry_delay_backs_off_and_caps_at_max() {
        assert_eq!(retry_delay(0), Duration::from_secs(1));
        assert_eq!(retry_delay(1), Duration::from_secs(2));
        assert_eq!(retry_delay(2), Duration::from_secs(4));
        assert_eq!(retry_delay(3), Duration::from_secs(8));
        assert_eq!(retry_delay(4), Duration::from_secs(10));
        assert_eq!(retry_delay(5), Duration::from_secs(10));
        assert_eq!(retry_delay(u32::MAX), Duration::from_secs(10));
    }

    #[tokio::test]
    async fn idle_connection_resumes_reordered_audio_without_losing_first_packet() {
        let (config, identity) = make_server_config().unwrap();
        let server = Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let state = Arc::new(SharedState::default());
        let client = tokio::spawn(run_session(
            server.local_addr().unwrap(),
            identity.sha256_fingerprint,
            [7; 16],
            state.clone(),
        ));
        let connection = server.accept().await.unwrap().await.unwrap();
        let (send, recv) = connection.accept_bi().await.unwrap();
        let mut writer = ControlWriter::new(send);
        let mut reader = ControlReader::new(recv);
        assert_eq!(
            reader.receive().await.unwrap(),
            ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
            }
        );
        for message in [
            ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
            ControlMessage::StreamInfo(StreamInfo {
                sample_rate: 48_000,
                channels: 2,
                sample_format: SampleFormat::I16Le,
                frame_duration_ms: 5,
            }),
            ControlMessage::Start,
        ] {
            writer.send(&message).await.unwrap();
        }
        assert_eq!(
            reader.receive().await.unwrap(),
            ControlMessage::ReceiverSession {
                reconnect_token: [7; 16],
                attempt: 0
            }
        );
        let sender = DatagramSender::new(connection.clone()).unwrap();
        for sequence in 0..6 {
            sender
                .send(&audio_stream_protocol::AudioPacket::new(
                    sequence,
                    u64::from(sequence) * 240,
                    vec![0; 960],
                ))
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.received_packets() < 6 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let playback = state.playback.load_full().unwrap();
        let ring = &playback.ring;
        assert!(playback.audio_active.load(Ordering::Acquire));
        writer
            .send(&ControlMessage::AudioIdle { next_sequence: 6 })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while playback.audio_active.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(state.state(), ClientState::Connected);

        writer
            .send(&ControlMessage::AudioResumed { next_sequence: 6 })
            .await
            .unwrap();
        for sequence in [5, 7, 6, 8, 9] {
            let payload: Vec<u8> = std::iter::repeat_n((sequence as i16 + 1).to_le_bytes(), 480)
                .flatten()
                .collect();
            sender
                .send(&audio_stream_protocol::AudioPacket::new(
                    sequence,
                    u64::from(sequence) * 240,
                    payload,
                ))
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while !playback.audio_active.load(Ordering::Acquire)
                || ring.available_samples() != 1_920
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let mut first_packet = [0; 480];
        assert_eq!(ring.read_into(&mut first_packet), 480);
        assert_eq!(first_packet, [7; 480]);

        writer
            .send(&ControlMessage::AudioIdle { next_sequence: 6 })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(playback.audio_active.load(Ordering::Acquire));
        assert_eq!(state.lost_packets(), 0);
        client.abort();
        assert!(client.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn automatic_retry_plays_sequence_zero_after_server_restart() {
        let (server_config, identity) = make_server_config().unwrap();
        let server =
            Endpoint::server(server_config.clone(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_address = server.local_addr().unwrap();
        let (close_server, wait_for_close) = tokio::sync::oneshot::channel();
        let (finish, wait_for_finish) = tokio::sync::oneshot::channel();
        let token = [8; 16];

        let server_task = tokio::spawn(async move {
            let mut server = server;
            let mut close = Some(wait_for_close);
            let mut restarted = None;
            for attempt in 0..2 {
                let incoming = timeout(Duration::from_secs(3), server.accept())
                    .await
                    .unwrap()
                    .unwrap();
                if let Some(at) = restarted {
                    assert!(Instant::now() - at >= RETRY_INITIAL_DELAY);
                }
                let connection = incoming.await.unwrap();
                let (send, recv) = connection.accept_bi().await.unwrap();
                let mut reader = ControlReader::new(recv);
                let mut writer = ControlWriter::new(send);
                let hello = ControlMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                };
                assert_eq!(reader.receive().await.unwrap(), hello);
                writer.send(&hello).await.unwrap();
                assert_eq!(
                    reader.receive().await.unwrap(),
                    ControlMessage::ReceiverSession {
                        reconnect_token: token,
                        attempt
                    }
                );
                writer
                    .send(&ControlMessage::StreamInfo(StreamInfo {
                        sample_rate: 48_000,
                        channels: 2,
                        sample_format: SampleFormat::I16Le,
                        frame_duration_ms: 5,
                    }))
                    .await
                    .unwrap();
                writer.send(&ControlMessage::Start).await.unwrap();
                if attempt == 0 {
                    writer
                        .send(&ControlMessage::AdjustVolume { steps: 1 })
                        .await
                        .unwrap();

                    writer
                        .send(&ControlMessage::SetVolume {
                            request_id: 56,
                            index: 4,
                            purpose: audio_stream_protocol::VolumePurpose::User,
                        })
                        .await
                        .unwrap();
                    let report = tokio::time::timeout(Duration::from_secs(2), reader.receive())
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(
                        matches!(report, ControlMessage::DeviceStatus(status) if status.request_id == 56 && status.volume == 4)
                    );
                    for (request_id, enabled) in [(57, true), (58, false)] {
                        writer
                            .send(&ControlMessage::CalibrationTone {
                                request_id,
                                enabled,
                            })
                            .await
                            .unwrap();
                        let report = tokio::time::timeout(Duration::from_secs(2), reader.receive())
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(
                            report,
                            ControlMessage::ToneState {
                                request_id,
                                playing: enabled,
                                failed: false
                            }
                        );
                    }
                }
                let sender = DatagramSender::new(connection.clone()).unwrap();
                let (first, value) = if attempt == 0 {
                    (1_000_000_u32, 11_i16)
                } else {
                    (0, 42)
                };
                for sequence in first..first + 6 {
                    let sample = if sequence == first { value } else { value - 1 };
                    let payload = sample.to_le_bytes().repeat(480);
                    sender
                        .send(&audio_stream_protocol::AudioPacket::new(
                            sequence,
                            u64::from(sequence) * 240,
                            payload,
                        ))
                        .unwrap();
                }
                if attempt == 1 {
                    wait_for_finish.await.unwrap();
                    return;
                }
                if let Some(close) = close.take() {
                    close.await.unwrap();
                    restarted = Some(Instant::now());
                    server.close(VarInt::from_u32(0), b"test server stopped");
                    drop((writer, reader, sender, connection));
                    server.wait_idle().await;
                    drop(server);
                    server = timeout(Duration::from_secs(2), async {
                        loop {
                            match Endpoint::server(server_config.clone(), server_address) {
                                Ok(endpoint) => break endpoint,
                                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                                Err(error) => panic!("could not restart test endpoint: {error}"),
                            }
                        }
                    })
                    .await
                    .unwrap();
                }
            }
        });

        let state = Arc::new(SharedState::default());
        state.begin_connecting();
        let client_task = tokio::spawn(run_session(
            server_address,
            identity.sha256_fingerprint,
            token,
            state.clone(),
        ));

        let (old, volume_adjustment) = timeout(Duration::from_secs(2), async {
            let mut volume_adjustment = 0;
            loop {
                if let Some(playback) = state.playback.load_full() {
                    volume_adjustment += playback.take_volume_adjustment();
                    let command = playback.device.take_command();
                    if command != 0 {
                        assert_eq!(command >> 24, 56);
                        assert_eq!(command & 0xffff, 4);
                        playback.device.report(audio_stream_protocol::DeviceStatus {
                            request_id: 56,
                            device_id: "test-device".into(),
                            name: "Test phone".into(),
                            volume: 4,
                            minimum: 0,
                            maximum: 15,
                            fixed: false,
                            speaker: true,
                            failed: false,
                        });
                    }
                    let request = playback.device.playback_request();
                    playback
                        .device
                        .report_playback(request, playback.device.tone_active());
                    if playback.ring.available_samples() >= 1_920 {
                        break (playback, volume_adjustment);
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(volume_adjustment, 1);
        assert!(old.device.enqueue(77, Some(9)));
        old.add_volume_adjustment(-5);
        close_server.send(()).unwrap();
        timeout(Duration::from_millis(500), async {
            while state.playback.load().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("old playback must be withdrawn during backoff");

        let new = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(playback) = state.playback.load_full()
                    && playback.ring.available_samples() >= 1_920
                {
                    break playback;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("restarted server must deliver playable PCM without a new client");
        assert_ne!(new.id, old.id);
        assert_eq!(new.device.take_command(), 0);
        assert_eq!(new.device.playback_request(), 0);
        assert_eq!(new.take_volume_adjustment(), 0);
        assert_eq!(state.jitter_buffer_ms(), 20);
        let mut pcm = [0; 480];
        assert_eq!(new.ring.read_into(&mut pcm), 480);
        assert_eq!(pcm, [42; 480]);
        finish.send(()).unwrap();
        server_task.await.unwrap();
        client_task.abort();
        assert!(client_task.await.unwrap_err().is_cancelled());
    }
}
