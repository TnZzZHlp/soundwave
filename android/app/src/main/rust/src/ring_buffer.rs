use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use audio_stream_protocol::{CHANNELS, SAMPLE_RATE};

/// Extra headroom above `MAX_JITTER_BUFFER_MS` so bursty Wi-Fi arrivals do not
/// immediately overwrite the oldest samples when the adaptive target is at max.
const PCM_RING_HEADROOM_MS: usize = 60;

/// Supports the largest automatic jitter target plus burst headroom. This is
/// only a hard stale-audio ceiling; normal occupancy follows the adaptive target.
pub const PCM_RING_CAPACITY_SAMPLES: usize =
    SAMPLE_RATE as usize * CHANNELS as usize * (crate::MAX_JITTER_BUFFER_MS + PCM_RING_HEADROOM_MS)
        / 1_000;

const SAMPLES_PER_WORD: usize = 4;

#[repr(align(64))]
struct Cursor(AtomicUsize);

/// A lock-free bounded PCM ring. Its public methods only need `&self`, so the
/// network producer and Kotlin's `AudioTrack` writer never contend on a mutex.
pub struct PcmRingBuffer {
    head: Cursor,
    tail: Cursor,
    words: Box<[AtomicU64]>,
    mask: usize,
    capacity: usize,
    underruns: AtomicU64,
    playback_target_samples: AtomicUsize,
    buffering: AtomicBool,
}

impl PcmRingBuffer {
    pub fn new(capacity_samples: usize) -> Self {
        assert!(capacity_samples > 0);
        let size = capacity_samples
            .div_ceil(SAMPLES_PER_WORD)
            .next_power_of_two();
        Self {
            head: Cursor(AtomicUsize::new(0)),
            tail: Cursor(AtomicUsize::new(0)),
            words: (0..size).map(|_| AtomicU64::new(0)).collect(),
            mask: size - 1,
            capacity: capacity_samples,
            underruns: AtomicU64::new(0),
            playback_target_samples: AtomicUsize::new(0),
            buffering: AtomicBool::new(false),
        }
    }

    pub fn write_pcm_le(&self, pcm: &[u8]) {
        let samples = pcm.len() / size_of::<i16>();
        let count = samples.min(self.capacity);
        let pcm = &pcm[(samples - count) * 2..];
        self.write(
            count,
            |index| u16::from_le_bytes([pcm[index * 2], pcm[index * 2 + 1]]),
            |start, words| {
                for (word, bytes) in words.iter().zip(pcm[start * 2..].chunks_exact(8)) {
                    word.store(
                        u64::from_le_bytes(bytes.try_into().unwrap()),
                        Ordering::Relaxed,
                    );
                }
            },
        );
    }

    pub fn write_silence(&self, samples: usize) {
        self.write(
            samples.min(self.capacity),
            |_| 0,
            |_, words| {
                for word in words {
                    word.store(0, Ordering::Relaxed);
                }
            },
        );
    }

    fn word(&self, cursor: usize) -> (&AtomicU64, usize) {
        let index = (cursor / SAMPLES_PER_WORD) & self.mask;
        (&self.words[index], cursor % SAMPLES_PER_WORD * 16)
    }

    fn word_slices(&self, cursor: usize, count: usize) -> [&[AtomicU64]; 2] {
        let suffix = &self.words[(cursor / SAMPLES_PER_WORD) & self.mask..];
        let first = count.min(suffix.len());
        [&suffix[..first], &self.words[..count - first]]
    }

    fn write(
        &self,
        count: usize,
        sample: impl Fn(usize) -> u16,
        fill: impl Fn(usize, &[AtomicU64]),
    ) {
        let tail = self.tail.0.load(Ordering::Relaxed);
        let next = tail.wrapping_add(count);
        let mut head = self.head.0.load(Ordering::Acquire);
        while tail.wrapping_sub(head) > self.capacity - count {
            match self.head.0.compare_exchange_weak(
                head,
                next.wrapping_sub(self.capacity),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => head = current,
            }
        }
        let (start, end) = aligned_range(tail, count, |i| {
            let (word, shift) = self.word(tail.wrapping_add(i));
            let retained = word.load(Ordering::Relaxed) & !(0xffff_u64 << shift);
            word.store(
                retained | (u64::from(sample(i)) << shift),
                Ordering::Relaxed,
            );
        });
        let [first, second] =
            self.word_slices(tail.wrapping_add(start), (end - start) / SAMPLES_PER_WORD);
        fill(start, first);
        if !second.is_empty() {
            fill(start + first.len() * SAMPLES_PER_WORD, second);
        }
        self.tail.0.store(next, Ordering::Release);
    }

    pub fn set_playback_target(&self, samples: usize) {
        self.playback_target_samples
            .store(samples.min(self.capacity), Ordering::Release);
    }

    pub fn begin_buffering(&self) {
        self.buffering.store(true, Ordering::Release);
    }

    /// This is the entire native audio callback path: atomically pop or fill
    /// silence. It allocates nothing and does no I/O or locking.
    pub fn read_into(&self, output: &mut [i16]) -> usize {
        let actual = loop {
            let buffering = self.buffering.load(Ordering::Acquire);
            let head = self.head.0.load(Ordering::Acquire);
            let tail = self.tail.0.load(Ordering::Acquire);
            let available = tail.wrapping_sub(head).min(self.capacity);
            if buffering {
                let required = self
                    .playback_target_samples
                    .load(Ordering::Acquire)
                    .max(output.len());
                if available < required {
                    output.fill(0);
                    return 0;
                }
                self.buffering.store(false, Ordering::Release);
            }

            let count = available.min(output.len());
            let (start, end) = aligned_range(head, count, |i| {
                let (word, shift) = self.word(head.wrapping_add(i));
                output[i] = (word.load(Ordering::Relaxed) >> shift) as i16;
            });
            let [first, second] =
                self.word_slices(head.wrapping_add(start), (end - start) / SAMPLES_PER_WORD);
            let (left, right) = output[start..end].split_at_mut(first.len() * SAMPLES_PER_WORD);
            read_words(first, left);
            if !second.is_empty() {
                read_words(second, right);
            }
            if self
                .head
                .0
                .compare_exchange(
                    head,
                    head.wrapping_add(count),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                break count;
            }
        };
        if actual < output.len() {
            output[actual..].fill(0);
            self.underruns.fetch_add(1, Ordering::Relaxed);
            if self.playback_target_samples.load(Ordering::Acquire) > 0 {
                self.begin_buffering();
            }
        }
        actual
    }

    pub fn clear(&self) {
        let mut head = self.head.0.load(Ordering::Acquire);
        loop {
            let tail = self.tail.0.load(Ordering::Acquire);
            match self
                .head
                .0
                .compare_exchange_weak(head, tail, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(current) => head = current,
            }
        }
    }

    pub fn available_samples(&self) -> usize {
        self.tail
            .0
            .load(Ordering::Acquire)
            .wrapping_sub(self.head.0.load(Ordering::Acquire))
            .min(self.capacity)
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }
}

fn aligned_range(cursor: usize, count: usize, edge: impl FnMut(usize)) -> (usize, usize) {
    if (cursor | count) % SAMPLES_PER_WORD == 0 {
        return (0, count);
    }
    let start = (cursor.wrapping_neg() % SAMPLES_PER_WORD).min(count);
    let end = count - (count - start) % SAMPLES_PER_WORD;
    (0..start).chain(end..count).for_each(edge);
    (start, end)
}

fn read_words(words: &[AtomicU64], output: &mut [i16]) {
    for (word, dst) in words.iter().zip(output.chunks_exact_mut(SAMPLES_PER_WORD)) {
        let packed = word.load(Ordering::Relaxed);
        dst.copy_from_slice(&[
            packed as i16,
            (packed >> 16) as i16,
            (packed >> 32) as i16,
            (packed >> 48) as i16,
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_waits_for_prefill_without_counting_startup_underruns() {
        let ring = PcmRingBuffer::new(8);
        ring.set_playback_target(4);
        ring.begin_buffering();
        let mut output = [0; 2];
        ring.write_pcm_le(&[1, 0, 2, 0]);
        assert_eq!(ring.read_into(&mut output), 0);
        assert_eq!(ring.available_samples(), 2);
        assert_eq!(ring.underruns(), 0);
        ring.write_pcm_le(&[3, 0, 4, 0]);
        assert_eq!(ring.read_into(&mut output), 2);
        assert_eq!(output, [1, 2]);
    }

    #[test]
    fn playback_rebuffers_after_underrun_without_repeated_empty_reads() {
        let ring = PcmRingBuffer::new(8);
        ring.set_playback_target(4);
        let mut output = [0; 2];
        assert_eq!(ring.read_into(&mut output), 0);
        assert_eq!(ring.underruns(), 1);
        ring.write_pcm_le(&[1, 0, 2, 0]);
        assert_eq!(ring.read_into(&mut output), 0);
        assert_eq!(ring.underruns(), 1);
        ring.write_pcm_le(&[3, 0, 4, 0]);
        assert_eq!(ring.read_into(&mut output), 2);
        assert_eq!(output, [1, 2]);
    }

    #[test]
    fn exact_capacity_wraps_across_slot_and_counter_boundaries() {
        let ring = PcmRingBuffer::new(3);
        ring.head.0.store(usize::MAX - 1, Ordering::Relaxed);
        ring.tail.0.store(usize::MAX - 1, Ordering::Relaxed);
        ring.write_pcm_le(&[1, 0, 2, 0, 3, 0]);
        assert_eq!(ring.available_samples(), 3);
        ring.write_pcm_le(&[4, 0]);
        let mut output = [0; 3];
        assert_eq!(ring.read_into(&mut output), 3);
        assert_eq!(output, [2, 3, 4]);
        assert_eq!(ring.available_samples(), 0);
        assert_eq!(ring.underruns(), 0);
    }

    #[test]
    fn silence_wraps_and_oversized_writes_keep_only_complete_samples() {
        let ring = PcmRingBuffer::new(3);
        ring.write_pcm_le(&[1, 0, 2, 0, 3, 0]);
        ring.write_silence(2);
        let mut output = [99; 3];
        assert_eq!(ring.read_into(&mut output), 3);
        assert_eq!(output, [3, 0, 0]);
        ring.write_silence(2);
        ring.write_pcm_le(&[4, 0, 5, 0, 6, 0, 0xff, 0xff, 7]);
        assert_eq!(ring.read_into(&mut output), 3);
        assert_eq!(output, [5, 6, -1]);
        ring.write_silence(usize::MAX);
        assert_eq!(ring.read_into(&mut output), 3);
        assert_eq!(output, [0; 3]);
    }

    #[test]
    fn clear_discards_wrapped_audio_without_resetting_prefill() {
        let ring = PcmRingBuffer::new(4);
        ring.set_playback_target(3);
        ring.begin_buffering();
        ring.write_silence(3);
        ring.write_pcm_le(&[1, 0, 2, 0]);
        ring.clear();
        ring.clear();
        assert_eq!(ring.available_samples(), 0);
        let mut output = [99; 2];
        ring.write_pcm_le(&[3, 0, 4, 0]);
        assert_eq!(ring.read_into(&mut output), 0);
        assert_eq!(output, [0, 0]);
        ring.write_silence(1);
        assert_eq!(ring.read_into(&mut output), 2);
        assert_eq!(output, [3, 4]);
        assert_eq!(ring.underruns(), 0);
    }

    #[test]
    fn concurrent_overflow_skips_forward_without_tearing_reads() {
        let ring = PcmRingBuffer::new(31);
        let pcm: Vec<_> = (1_i16..=30_000).flat_map(i16::to_le_bytes).collect();
        let mut last = 0;
        std::thread::scope(|scope| {
            let producer = scope.spawn(|| {
                for (i, block) in pcm.chunks_exact(100).enumerate() {
                    let batch = if i % 10 == 0 { block.len() } else { 10 };
                    for bytes in block.chunks_exact(batch) {
                        ring.write_pcm_le(bytes);
                    }
                    std::thread::yield_now();
                }
            });
            let mut output = [0; 13];
            let mut consume = || {
                let count = ring.read_into(&mut output);
                assert!(output[count..].iter().all(|&sample| sample == 0));
                if count == 0 {
                    return false;
                }
                assert!(output[0] > last);
                assert!(
                    output[..count]
                        .windows(2)
                        .all(|pair| pair[1] == pair[0] + 1)
                );
                last = output[count - 1];
                true
            };
            while !producer.is_finished() {
                if !consume() {
                    std::thread::yield_now();
                }
            }
            producer.join().unwrap();
            while consume() {}
        });
        assert_eq!(last, 30_000);
    }

    #[test]
    fn ring_overwrites_oldest_and_silences_underrun() {
        let ring = PcmRingBuffer::new(3);
        ring.write_pcm_le(&[1, 0, 2, 0, 3, 0, 4, 0]);
        let mut output = [99_i16; 5];
        assert_eq!(ring.read_into(&mut output), 3);
        assert_eq!(output, [2, 3, 4, 0, 0]);
        assert_eq!(ring.underruns(), 1);
    }
}
