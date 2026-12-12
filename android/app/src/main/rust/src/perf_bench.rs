use std::{hint::black_box, sync::Arc, time::Instant};

use audio_stream_protocol::{AudioPacket, SampleFormat, StreamInfo};
use bytes::Bytes;

use crate::{
    device_control::DeviceControl,
    jitter::JitterBuffer,
    receiver::ReceiverPipeline,
    ring_buffer::{PCM_RING_CAPACITY_SAMPLES, PcmRingBuffer},
    state::SharedState,
};

#[test]
#[ignore = "performance benchmark"]
fn bench_android_hot_paths() {
    // 1. PcmRingBuffer steady-state write + read (5 ms = 480 samples = 960 bytes)
    {
        const ITERS: usize = 50_000;
        let ring = PcmRingBuffer::new(PCM_RING_CAPACITY_SAMPLES);
        let pcm = vec![0x34u8; 960];
        let mut out = [0_i16; 480];

        // Prefill slightly
        ring.write_pcm_le(&pcm);
        ring.write_pcm_le(&pcm);

        let start = Instant::now();
        for _ in 0..ITERS {
            ring.write_pcm_le(black_box(&pcm));
            let n = ring.read_into(black_box(&mut out));
            black_box(n);
        }
        let elapsed = start.elapsed();
        println!(
            "ring::write+read (5ms/480 samples): {:.1} ns/op ({:.1} ns/sample)",
            elapsed.as_nanos() as f64 / ITERS as f64,
            elapsed.as_nanos() as f64 / (ITERS as f64 * 480.0),
        );
    }

    // 2. PcmRingBuffer overflow (drop-oldest)
    {
        const ITERS: usize = 10_000;
        let ring = PcmRingBuffer::new(PCM_RING_CAPACITY_SAMPLES);
        let pcm = vec![0x12u8; 960];
        // Fill completely
        for _ in 0..(PCM_RING_CAPACITY_SAMPLES / 480 + 2) {
            ring.write_pcm_le(&pcm);
        }
        let start = Instant::now();
        for _ in 0..ITERS {
            ring.write_pcm_le(black_box(&pcm));
        }
        let elapsed = start.elapsed();
        println!(
            "ring::write_overflow (5ms/480 samples): {:.1} ns/op",
            elapsed.as_nanos() as f64 / ITERS as f64,
        );
    }

    // 3. PcmRingBuffer clear
    {
        const ITERS: usize = 2_000;
        let ring = PcmRingBuffer::new(PCM_RING_CAPACITY_SAMPLES);
        let pcm = vec![0x12u8; 960];
        let mut total_ns = 0u128;
        for _ in 0..ITERS {
            for _ in 0..10 {
                ring.write_pcm_le(&pcm);
            }
            let start = Instant::now();
            ring.clear();
            total_ns += start.elapsed().as_nanos();
        }
        println!(
            "ring::clear (4800 samples): {:.1} ns/op",
            total_ns as f64 / ITERS as f64,
        );
    }

    // 4. JitterBuffer in-order steady state
    {
        const ITERS: usize = 200_000;
        let mut jitter = JitterBuffer::new(4);
        let payload = Bytes::from(vec![0u8; 960]);
        for seq in 0..4u32 {
            let _ = jitter.push(AudioPacket::new(seq, u64::from(seq) * 240, payload.clone()));
        }
        let start = Instant::now();
        for i in 4..(4 + ITERS as u32) {
            let out = jitter.push(AudioPacket::new(i, u64::from(i) * 240, payload.clone()));
            black_box(out);
        }
        let elapsed = start.elapsed();
        println!(
            "jitter::push (in-order): {:.1} ns/op",
            elapsed.as_nanos() as f64 / ITERS as f64,
        );

        let first = 4 + ITERS as u32;
        let start = Instant::now();
        for seq in first..first + ITERS as u32 {
            jitter.push_with(
                AudioPacket::new(seq, u64::from(seq) * 240, payload.clone()),
                |output| {
                    black_box(output);
                },
            );
        }
        let elapsed = start.elapsed();
        println!(
            "jitter::push_with (in-order): {:.1} ns/op",
            elapsed.as_nanos() as f64 / ITERS as f64,
        );
    }

    // 5. JitterBuffer minor reordering (swap every pair)
    {
        const ITERS: usize = 100_000;
        let mut jitter = JitterBuffer::new(4);
        let payload = Bytes::from(vec![0u8; 960]);
        for seq in 0..4u32 {
            let _ = jitter.push(AudioPacket::new(seq, u64::from(seq) * 240, payload.clone()));
        }
        let start = Instant::now();
        for pair in 0..(ITERS as u32 / 2) {
            let base = 4 + pair * 2;
            let a = jitter.push(AudioPacket::new(
                base + 1,
                u64::from(base + 1) * 240,
                payload.clone(),
            ));
            let b = jitter.push(AudioPacket::new(
                base,
                u64::from(base) * 240,
                payload.clone(),
            ));
            black_box((a, b));
        }
        let elapsed = start.elapsed();
        println!(
            "jitter::push (reordered pairs): {:.1} ns/op",
            elapsed.as_nanos() as f64 / ITERS as f64,
        );

        let first = 4 + ITERS as u32;
        let start = Instant::now();
        for i in first..first + ITERS as u32 {
            let seq = i ^ 1;
            jitter.push_with(
                AudioPacket::new(seq, u64::from(seq) * 240, payload.clone()),
                |output| {
                    black_box(output);
                },
            );
        }
        let elapsed = start.elapsed();
        println!(
            "jitter::push_with (reordered pairs): {:.1} ns/op",
            elapsed.as_nanos() as f64 / ITERS as f64,
        );
    }

    // 6. ReceiverPipeline::handle_packet + ring.read_into (5 ms end-to-end native)
    {
        const ITERS: usize = 50_000;
        let ring = Arc::new(PcmRingBuffer::new(PCM_RING_CAPACITY_SAMPLES));
        let state = Arc::new(SharedState::default());
        let stream = StreamInfo {
            sample_rate: 48_000,
            channels: 2,
            sample_format: SampleFormat::I16Le,
            frame_duration_ms: 5,
        };
        let mut pipeline = ReceiverPipeline::new(stream, ring.clone(), state).unwrap();
        let payload = Bytes::from(vec![0x5Au8; 960]);
        for seq in 0..4u32 {
            pipeline.handle_packet(AudioPacket::new(seq, u64::from(seq) * 240, payload.clone()));
        }
        let mut out = [0_i16; 480];
        let start = Instant::now();
        for seq in 4..(4 + ITERS as u32) {
            pipeline.handle_packet(AudioPacket::new(seq, u64::from(seq) * 240, payload.clone()));
            let n = ring.read_into(black_box(&mut out));
            black_box(n);
        }
        let elapsed = start.elapsed();
        println!(
            "receiver::handle_packet+read_into (5ms): {:.1} ns/op",
            elapsed.as_nanos() as f64 / ITERS as f64,
        );
    }

    // 7. DeviceControl ordinary playback hot path (no tone active)
    {
        const ITERS: usize = 500_000;
        let control = DeviceControl::default();
        let mut out = [0_i16; 480];
        let start = Instant::now();
        for _ in 0..ITERS {
            let req = control.playback_request();
            let active = control.read_tone(black_box(&mut out));
            black_box((req, active));
        }
        let elapsed = start.elapsed();
        println!(
            "device_control::playback_request+read_tone (idle): {:.1} ns/op",
            elapsed.as_nanos() as f64 / ITERS as f64,
        );
    }
}
