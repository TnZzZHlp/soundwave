use std::time::Duration;

use tokio::time::Instant;

use crate::jitter::sequence_is_before;

const MEDIA_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_DRAIN_TIME: Duration = Duration::from_millis(150);

pub struct MediaState {
    newest_sequence: Option<u32>,
    idle_boundary: Option<u32>,
    pub idle_deadline: Option<Instant>,
    pub media_deadline: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PacketAction {
    Ignore,
    Play,
    Resume(u32),
}

impl MediaState {
    pub fn new(now: Instant) -> Self {
        Self {
            newest_sequence: None,
            idle_boundary: None,
            idle_deadline: None,
            media_deadline: Some(now + MEDIA_TIMEOUT),
        }
    }

    pub fn idle(&mut self, next_sequence: u32, now: Instant) {
        if self.is_unplayed(next_sequence) {
            self.idle_boundary = Some(next_sequence);
            self.idle_deadline = Some(now + IDLE_DRAIN_TIME);
            self.media_deadline = None;
        }
    }

    pub fn resumed(&mut self, next_sequence: u32, now: Instant) {
        if self.is_unplayed(next_sequence) {
            self.media_deadline = Some(now + MEDIA_TIMEOUT);
        }
    }

    pub fn has_idle_boundary(&self) -> bool {
        self.idle_boundary.is_some()
    }

    pub fn packet(&mut self, sequence: u32, now: Instant) -> PacketAction {
        let mut action = PacketAction::Play;
        if let Some(boundary) = self.idle_boundary {
            if sequence_is_before(sequence, boundary) {
                return if self.idle_deadline.is_some() {
                    PacketAction::Play
                } else {
                    PacketAction::Ignore
                };
            }
            self.idle_boundary = None;
            self.idle_deadline = None;
            action = PacketAction::Resume(boundary);
        }
        if self.is_unplayed(sequence) {
            self.newest_sequence = Some(sequence);
            self.media_deadline = Some(now + MEDIA_TIMEOUT);
        }
        action
    }

    fn is_unplayed(&self, sequence: u32) -> bool {
        self.newest_sequence
            .is_none_or(|newest| sequence_is_before(newest, sequence))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_has_no_deadline_but_reliable_resume_detects_missing_datagrams() {
        let now = Instant::now();
        let mut media = MediaState::new(now);
        assert_eq!(media.packet(u32::MAX, now), PacketAction::Play);
        media.idle(0, now);
        media.idle_deadline = None;
        assert_eq!(media.packet(u32::MAX, now), PacketAction::Ignore);
        assert_eq!(media.media_deadline, None);

        let later = now + Duration::from_secs(60);
        media.resumed(0, later);
        assert_eq!(media.media_deadline, Some(later + MEDIA_TIMEOUT));
        assert_eq!(media.packet(0, later), PacketAction::Resume(0));
        media.idle(0, later);
        assert!(!media.has_idle_boundary());
    }
}
