use audio_stream_protocol::AudioPacket;

/// One item ready to enter the PCM ring. Lost packets intentionally become
/// silence; playback never waits indefinitely for an old datagram.
#[derive(Debug)]
pub enum JitterOutput {
    Audio(AudioPacket),
    Silence,
}

pub struct JitterBuffer {
    expected_sequence: Option<u32>,
    slots: Vec<Option<AudioPacket>>,
    mask: usize,
    occupied: Vec<usize>,
    buffered: usize,
    target_packets: usize,
    max_packets: usize,
    started: bool,
    lost_packets: u64,
    late_packets: u64,
}

impl JitterBuffer {
    pub fn new(target_packets: usize) -> Self {
        let target_packets = target_packets.max(1);
        let max_packets = target_packets.saturating_mul(3).max(4);
        let size = (max_packets + 1).next_power_of_two();
        Self {
            expected_sequence: None,
            slots: vec![None; size],
            mask: size - 1,
            occupied: Vec::with_capacity(size),
            buffered: 0,
            target_packets,
            max_packets,
            started: false,
            lost_packets: 0,
            late_packets: 0,
        }
    }

    pub fn restart(&mut self, next_sequence: u32) {
        self.clear_slots();
        self.expected_sequence = Some(next_sequence);
        self.started = false;
    }

    fn clear_slots(&mut self) {
        for index in self.occupied.drain(..) {
            self.slots[index] = None;
        }
        self.buffered = 0;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn push(&mut self, packet: AudioPacket) -> Vec<JitterOutput> {
        let mut outputs = Vec::new();
        self.push_with(packet, |output| outputs.push(output));
        outputs
    }

    pub fn push_with<F: FnMut(JitterOutput)>(&mut self, packet: AudioPacket, mut emit: F) {
        let sequence = packet.sequence;
        let expected = *self.expected_sequence.get_or_insert(sequence);
        if self.started && self.buffered == 0 && sequence == expected {
            self.expected_sequence = Some(expected.wrapping_add(1));
            emit(JitterOutput::Audio(packet));
            return;
        }
        if sequence_is_before(sequence, expected) {
            self.late_packets = self.late_packets.saturating_add(1);
            return;
        }

        let distance = sequence.wrapping_sub(expected) as usize;
        if distance > self.max_packets {
            let missing = distance - self.buffered;
            self.lost_packets = self.lost_packets.saturating_add(missing as u64);
            self.clear_slots();
            self.expected_sequence = Some(sequence);
        }

        let index = sequence as usize & self.mask;
        if self.slots[index].is_some() {
            return;
        }
        self.slots[index] = Some(packet);
        self.occupied.push(index);
        self.buffered += 1;
        if !self.started {
            if self.buffered < self.target_packets {
                return;
            }
            self.started = true;
        }
        self.drain_ready(emit);
    }

    pub const fn lost_packets(&self) -> u64 {
        self.lost_packets
    }

    pub const fn late_packets(&self) -> u64 {
        self.late_packets
    }

    pub const fn target_packets(&self) -> usize {
        self.target_packets
    }

    pub const fn is_started(&self) -> bool {
        self.started
    }

    pub fn increase_target(&mut self, additional_packets: usize, maximum_packets: usize) -> bool {
        let maximum_packets = maximum_packets.max(1);
        if self.target_packets >= maximum_packets {
            return false;
        }
        self.target_packets = self
            .target_packets
            .saturating_add(additional_packets.max(1))
            .min(maximum_packets);
        self.max_packets = self.target_packets.saturating_mul(3).max(4);
        if self.max_packets > self.mask {
            let size = (self.max_packets + 1).next_power_of_two();
            self.mask = size - 1;
            let mut slots = vec![None; size];
            self.occupied.reserve(size - self.buffered);
            for index in &mut self.occupied {
                let packet = self.slots[*index].take().unwrap();
                *index = packet.sequence as usize & self.mask;
                slots[*index] = Some(packet);
            }
            self.slots = slots;
        }
        true
    }

    /// Maximum out-of-order packets to wait before declaring a missing packet
    /// lost. Kept strictly below `target_packets` once target >= 3 so a single
    /// lost datagram does not drain the entire PCM ring buffer.
    const fn reorder_wait_packets(&self) -> usize {
        if self.target_packets <= 2 {
            self.target_packets
        } else if self.target_packets == 3 {
            2
        } else {
            3
        }
    }

    fn drain_ready(&mut self, mut emit: impl FnMut(JitterOutput)) {
        let mut expected = self.expected_sequence.unwrap();
        while self.buffered != 0 {
            let index = expected as usize & self.mask;
            let output = if let Some(packet) = self.slots[index].take() {
                self.buffered -= 1;
                JitterOutput::Audio(packet)
            } else if self.buffered >= self.reorder_wait_packets() {
                self.lost_packets = self.lost_packets.saturating_add(1);
                JitterOutput::Silence
            } else {
                break;
            };
            expected = expected.wrapping_add(1);
            emit(output);
        }
        self.expected_sequence = Some(expected);
        if self.buffered == 0 {
            self.occupied.clear();
        } else if self.buffered != self.occupied.len() {
            self.occupied.retain(|&index| self.slots[index].is_some());
        }
    }
}

pub(super) const fn sequence_is_before(sequence: u32, reference: u32) -> bool {
    let distance = sequence.wrapping_sub(reference);
    distance != 0 && distance >= (1_u32 << 31)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn packet(sequence: u32) -> AudioPacket {
        AudioPacket {
            sequence,
            timestamp: u64::from(sequence) * 480,
            payload: Bytes::from_static(&[0, 0]),
        }
    }

    fn sequences(outputs: Vec<JitterOutput>) -> Vec<u32> {
        outputs
            .into_iter()
            .map(|output| match output {
                JitterOutput::Audio(packet) => packet.sequence,
                JitterOutput::Silence => 0,
            })
            .collect()
    }

    #[test]
    fn duplicate_copy_while_buffered_is_ignored() {
        let mut jitter = JitterBuffer::new(2);
        let _ = jitter.push(packet(1));
        let _ = jitter.push(packet(1)); // duplicate, still buffered
        assert_eq!(jitter.late_packets(), 0);
        assert_eq!(sequences(jitter.push(packet(2))), vec![1, 2]);
        assert_eq!(jitter.late_packets(), 0);
        assert_eq!(jitter.lost_packets(), 0);
    }

    #[test]
    fn handles_minor_reordering() {
        let mut jitter = JitterBuffer::new(2);
        assert_eq!(sequences(jitter.push(packet(1))), Vec::<u32>::new());
        assert_eq!(sequences(jitter.push(packet(2))), vec![1, 2]);
        assert_eq!(sequences(jitter.push(packet(4))), Vec::<u32>::new());
        assert_eq!(sequences(jitter.push(packet(3))), vec![3, 4]);
        assert_eq!(jitter.lost_packets(), 0);
    }

    #[test]
    fn reorders_across_sequence_wrap() {
        let mut jitter = JitterBuffer::new(2);
        let _ = jitter.push(packet(u32::MAX - 1));
        assert_eq!(
            sequences(jitter.push(packet(u32::MAX))),
            vec![u32::MAX - 1, u32::MAX]
        );
        assert!(jitter.push(packet(1)).is_empty());
        assert_eq!(sequences(jitter.push(packet(0))), vec![0, 1]);
        assert_eq!(jitter.late_packets(), 0);
        assert_eq!(jitter.lost_packets(), 0);
    }

    #[test]
    fn increases_target_until_cap() {
        let mut jitter = JitterBuffer::new(2);
        assert_eq!(jitter.target_packets(), 2);
        assert!(jitter.increase_target(2, 5));
        assert_eq!(jitter.target_packets(), 4);
        assert!(!jitter.is_started());
        assert!(jitter.increase_target(2, 5));
        assert_eq!(jitter.target_packets(), 5);
        assert!(!jitter.increase_target(2, 5));
    }

    #[test]
    fn increasing_target_after_start_does_not_stall_playback() {
        let mut jitter = JitterBuffer::new(2);
        let _ = jitter.push(packet(0));
        assert_eq!(sequences(jitter.push(packet(1))), vec![0, 1]);
        assert!(jitter.is_started());

        assert!(jitter.increase_target(2, 10));
        assert!(jitter.is_started());
        assert_eq!(sequences(jitter.push(packet(2))), vec![2]);
    }

    #[test]
    fn single_lost_packet_does_not_wait_for_full_large_target() {
        let mut jitter = JitterBuffer::new(10);
        for seq in 0..10 {
            let _ = jitter.push(packet(seq));
        }
        assert!(jitter.is_started());

        // Packet 10 is lost; arriving 11, 12 wait for minor reordering, then 13
        // triggers silence for 10 and flushes 11..=13 without draining a 10-packet ring.
        assert!(jitter.push(packet(11)).is_empty());
        assert!(jitter.push(packet(12)).is_empty());
        assert_eq!(sequences(jitter.push(packet(13))), vec![0, 11, 12, 13]);
        assert_eq!(jitter.lost_packets(), 1);
    }

    #[test]
    fn converts_missing_packet_to_silence() {
        let mut jitter = JitterBuffer::new(2);
        let _ = jitter.push(packet(1));
        assert_eq!(sequences(jitter.push(packet(2))), vec![1, 2]);
        let _ = jitter.push(packet(4));
        assert_eq!(sequences(jitter.push(packet(5))), vec![0, 4, 5]);
        assert_eq!(jitter.lost_packets(), 1);
    }

    #[test]
    fn increasing_target_reindexes_buffered_packets() {
        let mut jitter = JitterBuffer::new(2);
        let _ = jitter.push(packet(6));
        let _ = jitter.push(packet(7));
        assert!(jitter.push(packet(9)).is_empty());
        assert!(jitter.increase_target(2, 10));
        assert!(jitter.push(packet(9)).is_empty());
        assert_eq!(sequences(jitter.push(packet(8))), vec![8, 9]);
        assert_eq!(jitter.lost_packets(), 0);
    }

    #[test]
    fn far_gap_across_wrap_counts_only_missing_sequences() {
        let mut jitter = JitterBuffer::new(2);
        let _ = jitter.push(packet(u32::MAX - 3));
        let _ = jitter.push(packet(u32::MAX - 2));
        assert!(jitter.push(packet(u32::MAX)).is_empty());
        assert_eq!(sequences(jitter.push(packet(7))), vec![7]);
        assert_eq!(jitter.lost_packets(), 8);
        assert_eq!(sequences(jitter.push(packet(8))), vec![8]);
    }

    #[test]
    fn resynchronizes_after_far_gap_without_unbounded_silence() {
        let mut jitter = JitterBuffer::new(2);
        let _ = jitter.push(packet(0));
        assert_eq!(sequences(jitter.push(packet(1))), vec![0, 1]);

        let far_sequence = 10_000;
        let output = jitter.push(packet(far_sequence));
        assert_eq!(sequences(output), vec![far_sequence]);
        let output = jitter.push(packet(far_sequence + 1));
        assert_eq!(sequences(output), vec![far_sequence + 1]);
        assert_eq!(jitter.lost_packets(), u64::from(far_sequence - 2));

        assert_eq!(
            sequences(jitter.push(packet(far_sequence + 2))),
            vec![far_sequence + 2]
        );
    }
}
