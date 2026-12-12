use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

use audio_stream_protocol::AudioPacket;
use bytes::{Bytes, BytesMut};

struct CountingAlloc;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: Delegates directly to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegates directly to the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure<T>(name: &str, mut operation: impl FnMut() -> T) {
    const ITERS: usize = 200_000;
    black_box(operation());
    ALLOC_COUNT.store(0, Ordering::Relaxed);
    ALLOC_BYTES.store(0, Ordering::Relaxed);
    let start = Instant::now();
    for _ in 0..ITERS {
        black_box(operation());
    }
    let elapsed = start.elapsed();
    let allocs = ALLOC_COUNT.load(Ordering::Relaxed);
    let bytes = ALLOC_BYTES.load(Ordering::Relaxed);
    println!(
        "protocol::AudioPacket::{name}: {:.1} ns/op | {:.2} allocs/op | {:.1} B/op",
        elapsed.as_nanos() as f64 / ITERS as f64,
        allocs as f64 / ITERS as f64,
        bytes as f64 / ITERS as f64,
    );
}

#[test]
#[ignore = "performance benchmark"]
fn bench_protocol_audio_packet() {
    let payload = Bytes::from(vec![0x5Au8; 960]);
    let packet = AudioPacket::new(42, 480 * 42, payload);
    let encoded = packet.encode();
    let samples = [0x5A5A_i16; 480];
    let mut slab = BytesMut::with_capacity(64 * 1024);

    measure("encode (5ms/960B)", || packet.encode());
    measure("encode (5ms/960B, including PCM conversion)", || {
        let mut payload = Vec::with_capacity(size_of_val(&samples));
        for sample in black_box(&samples) {
            payload.extend_from_slice(&sample.to_le_bytes());
        }
        AudioPacket::new(packet.sequence, packet.timestamp, payload).encode()
    });
    measure("encode_i16_pcm_into (5ms/960B, reused slab)", || {
        AudioPacket::encode_i16_pcm_into(
            packet.sequence,
            packet.timestamp,
            black_box(&samples),
            &mut slab,
        )
    });
    measure("decode (5ms/972B)", || {
        AudioPacket::decode(encoded.clone()).unwrap()
    });
    measure("decode_bytes (5ms/972B)", || {
        AudioPacket::decode_bytes(encoded.clone()).unwrap()
    });
}
