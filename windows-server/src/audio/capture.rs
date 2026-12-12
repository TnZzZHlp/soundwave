use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError, bounded};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use wasapi::{
    Direction, SampleType, ShareMode, WasapiError, WaveFormat, get_default_device, initialize_mta,
};

use super::{PcmBlock, convert::f32_le_to_i16, transmission::AudioTransmissionGate};

const TARGET_SAMPLE_RATE: usize = 48_000;
const TARGET_CHANNELS: usize = 2;
const TARGET_FLOAT_BYTES_PER_FRAME: usize = TARGET_CHANNELS * std::mem::size_of::<f32>();
const SILENCE_FALLBACK_BLOCKS: usize = 5;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("Windows COM 初始化失败：{0}")]
    Com(String),
    #[error("WASAPI 错误：{0}")]
    Wasapi(#[from] WasapiError),
    #[error("输入输出错误：{0}")]
    Io(#[from] io::Error),
    #[error("WASAPI 返回了无效的 {0} 字节 f32 采集缓冲区")]
    InvalidCaptureBytes(usize),
    #[error("Windows 默认输出设备已更改")]
    DefaultDeviceChanged,
    #[error("采集线程异常终止")]
    ThreadPanicked,
}

/// Starts a dedicated WASAPI capture thread. The sender/receiver pair represents
/// a bounded queue; when full, the capture side evicts an old block before trying
/// to enqueue the newest block, keeping latency bounded.
pub fn spawn_loopback_capture(
    sender: Sender<PcmBlock>,
    eviction_receiver: Receiver<PcmBlock>,
    stop: CancellationToken,
    dropped_blocks: Arc<AtomicU64>,
    transmission: AudioTransmissionGate,
) -> io::Result<thread::JoinHandle<Result<(), AudioError>>> {
    thread::Builder::new()
        .name("wasapi-loopback".to_owned())
        .spawn(move || {
            let _cancel_on_exit = stop.clone().drop_guard();
            capture_loop(
                sender,
                eviction_receiver,
                stop,
                dropped_blocks,
                transmission,
            )
        })
}

/// Debug capture mode used to validate WASAPI loopback before introducing a
/// network client. Output is raw 48 kHz stereo signed i16 little-endian PCM.
pub fn record_to_pcm(path: &Path, duration: Duration) -> Result<(), AudioError> {
    let (sender, receiver) = bounded(8);
    let stop = CancellationToken::new();
    let dropped = Arc::new(AtomicU64::new(0));
    let capture = spawn_loopback_capture(
        sender,
        receiver.clone(),
        stop.clone(),
        dropped,
        AudioTransmissionGate::enabled(),
    )?;
    let mut output = BufWriter::new(File::create(path)?);
    let mut pcm = [[0_u8; 2]; PcmBlock::SAMPLE_COUNT];
    let deadline = Instant::now() + duration;

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining.min(Duration::from_millis(250))) {
            Ok(block) => {
                for (bytes, sample) in pcm.iter_mut().zip(&block.samples) {
                    *bytes = sample.to_le_bytes();
                }
                output.write_all(pcm.as_flattened())?;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }

    stop.cancel();
    capture.join().map_err(|_| AudioError::ThreadPanicked)??;
    output.flush()?;
    Ok(())
}

fn capture_loop(
    sender: Sender<PcmBlock>,
    eviction_receiver: Receiver<PcmBlock>,
    stop: CancellationToken,
    dropped_blocks: Arc<AtomicU64>,
    transmission: AudioTransmissionGate,
) -> Result<(), AudioError> {
    initialize_mta()
        .ok()
        .map_err(|error| AudioError::Com(error.to_string()))?;
    let device = get_default_device(&Direction::Render)?;
    let device_id = device.get_id()?;
    let mut audio_client = device.get_iaudioclient()?;

    // Shared-mode WASAPI performs mature Windows sample-rate/channel conversion
    // from the actual device mix format into this fixed capture format.
    let target_format = WaveFormat::new(
        32,
        32,
        &SampleType::Float,
        TARGET_SAMPLE_RATE,
        TARGET_CHANNELS,
        None,
    );
    let (default_period, _minimum_period) = audio_client.get_periods()?;
    // Request a 20 ms (or 2x default period) WASAPI shared-mode buffer to
    // prevent driver ring overruns under OS scheduling jitter. Event-driven
    // capture still wakes on every device period, so this adds no latency.
    let buffer_duration = default_period.saturating_mul(2).max(200_000);
    audio_client.initialize_client(
        &target_format,
        buffer_duration,
        &Direction::Capture,
        &ShareMode::Shared,
        true,
    )?;
    let event = audio_client.set_get_eventhandle()?;
    let capture_client = audio_client.get_audiocaptureclient()?;
    let max_buffer_bytes =
        audio_client.get_bufferframecount()? as usize * TARGET_FLOAT_BYTES_PER_FRAME;

    let mut raw = vec![0_u8; max_buffer_bytes.max(TARGET_FLOAT_BYTES_PER_FRAME)];
    let mut assembler = BlockAssembler::default();
    audio_client.start_stream()?;
    let mut next_device_check = Instant::now() + Duration::from_secs(3);

    let capture_result = loop {
        if stop.is_cancelled() {
            break Ok(());
        }

        if !transmission.is_enabled() {
            audio_client.stop_stream()?;
            audio_client.reset_stream()?;
            assembler.reset_block();
            while eviction_receiver.try_recv().is_ok() {}
            transmission.wait_until_enabled(&stop);
            if stop.is_cancelled() {
                return Ok(());
            }
            audio_client.start_stream()?;
        }

        if Instant::now() >= next_device_check {
            if get_default_device(&Direction::Render)?.get_id()? != device_id {
                break Err(AudioError::DefaultDeviceChanged);
            }
            next_device_check = Instant::now() + Duration::from_secs(3);
        }

        loop {
            let Some(next_frames) = capture_client.get_next_nbr_frames()? else {
                break;
            };
            if next_frames == 0 {
                break;
            }

            let byte_len = next_frames as usize * TARGET_FLOAT_BYTES_PER_FRAME;
            if raw.len() < byte_len {
                raw.resize(byte_len, 0);
            }
            let (frames_read, flags) = capture_client.read_from_device(&mut raw[..byte_len])?;
            let sample_count = frames_read as usize * TARGET_CHANNELS;

            if flags.silent {
                assembler.push_silence(sample_count, &sender, &eviction_receiver, &dropped_blocks);
            } else {
                let bytes = &raw[..frames_read as usize * TARGET_FLOAT_BYTES_PER_FRAME];
                let (samples, remainder) = bytes.as_chunks::<4>();
                if !remainder.is_empty() {
                    return Err(AudioError::InvalidCaptureBytes(bytes.len()));
                }
                assembler.push_samples(samples, &sender, &eviction_receiver, &dropped_blocks);
            }
        }

        match event.wait_for_event(50) {
            Ok(()) => {}
            // A device with no active render stream may not signal loopback
            // events. Emit a bounded 50 ms silent fallback so the client remains
            // clocked without racing a normally scheduled device callback.
            Err(WasapiError::EventTimeout) => assembler.push_silence(
                PcmBlock::SAMPLE_COUNT * SILENCE_FALLBACK_BLOCKS,
                &sender,
                &eviction_receiver,
                &dropped_blocks,
            ),
            Err(error) => {
                warn!(%error, "WASAPI loopback event wait failed");
                break Err(AudioError::Wasapi(error));
            }
        }
    };

    let stop_result = audio_client.stop_stream();
    capture_result?;
    stop_result?;
    debug!("WASAPI loopback capture stopped");
    Ok(())
}

struct BlockAssembler {
    timestamp: u64,
    filled: usize,
    is_silent: bool,
    samples: [i16; PcmBlock::SAMPLE_COUNT],
}

impl Default for BlockAssembler {
    fn default() -> Self {
        Self {
            timestamp: 0,
            filled: 0,
            is_silent: true,
            samples: [0; PcmBlock::SAMPLE_COUNT],
        }
    }
}

impl BlockAssembler {
    fn reset_block(&mut self) {
        self.filled = 0;
        self.is_silent = true;
    }

    fn push_silence(
        &mut self,
        mut count: usize,
        sender: &Sender<PcmBlock>,
        eviction_receiver: &Receiver<PcmBlock>,
        dropped_blocks: &AtomicU64,
    ) {
        while count > 0 {
            let len = count.min(PcmBlock::SAMPLE_COUNT - self.filled);
            self.samples[self.filled..self.filled + len].fill(0);
            self.advance(len, sender, eviction_receiver, dropped_blocks);
            count -= len;
        }
    }

    fn push_samples(
        &mut self,
        mut samples: &[[u8; 4]],
        sender: &Sender<PcmBlock>,
        eviction_receiver: &Receiver<PcmBlock>,
        dropped_blocks: &AtomicU64,
    ) {
        while !samples.is_empty() {
            let len = samples.len().min(PcmBlock::SAMPLE_COUNT - self.filled);
            let (chunk, rest) = samples.split_at(len);
            let output = &mut self.samples[self.filled..self.filled + len];
            f32_le_to_i16(chunk, output);
            self.is_silent = self.is_silent && output.iter().all(|&sample| sample == 0);
            self.advance(len, sender, eviction_receiver, dropped_blocks);
            samples = rest;
        }
    }

    fn advance(
        &mut self,
        len: usize,
        sender: &Sender<PcmBlock>,
        eviction_receiver: &Receiver<PcmBlock>,
        dropped_blocks: &AtomicU64,
    ) {
        self.filled += len;
        if self.filled != PcmBlock::SAMPLE_COUNT {
            return;
        }

        let block = PcmBlock {
            timestamp: self.timestamp,
            is_silent: self.is_silent,
            samples: self.samples,
        };
        self.timestamp = self
            .timestamp
            .wrapping_add((PcmBlock::SAMPLE_COUNT / TARGET_CHANNELS) as u64);
        self.reset_block();
        enqueue_latest(sender, eviction_receiver, block, dropped_blocks);
    }
}

fn enqueue_latest(
    sender: &Sender<PcmBlock>,
    eviction_receiver: &Receiver<PcmBlock>,
    block: PcmBlock,
    dropped_blocks: &AtomicU64,
) -> bool {
    match sender.try_send(block) {
        Ok(()) => true,
        Err(TrySendError::Full(block)) => {
            match eviction_receiver.try_recv() {
                Ok(_) => {
                    // Evict the oldest queued block so the newly captured audio
                    // remains close to real time rather than accumulating delay.
                    dropped_blocks.fetch_add(1, Ordering::Relaxed);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    dropped_blocks.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
            }
            match sender.try_send(block) {
                Ok(()) => true,
                Err(_) => {
                    dropped_blocks.fetch_add(1, Ordering::Relaxed);
                    false
                }
            }
        }
        Err(TrySendError::Disconnected(_)) => {
            dropped_blocks.fetch_add(1, Ordering::Relaxed);
            false
        }
    }
}
