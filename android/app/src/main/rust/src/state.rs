use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
};

use arc_swap::ArcSwapOption;

use crate::{
    device_control::DeviceControl,
    ring_buffer::{PCM_RING_CAPACITY_SAMPLES, PcmRingBuffer},
};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

const MAX_PENDING_VOLUME_STEPS: i32 = 100;

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientState {
    Idle = 0,
    Connecting = 1,
    Connected = 2,
    Disconnected = 3,
    Error = 4,
}

impl ClientState {
    pub const fn from_raw(value: i32) -> Self {
        match value {
            1 => Self::Connecting,
            2 => Self::Connected,
            3 => Self::Disconnected,
            4 => Self::Error,
            _ => Self::Idle,
        }
    }
}

pub struct PlaybackSession {
    pub id: u64,
    pub ring: Arc<PcmRingBuffer>,
    pub device: DeviceControl,
    pub audio_active: AtomicBool,
    volume_adjustment: Mutex<i32>,
}

impl PlaybackSession {
    pub fn new() -> Self {
        Self {
            id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            ring: Arc::new(PcmRingBuffer::new(PCM_RING_CAPACITY_SAMPLES)),
            device: DeviceControl::default(),
            audio_active: AtomicBool::new(false),
            volume_adjustment: Mutex::new(0),
        }
    }

    pub fn add_volume_adjustment(&self, steps: i8) {
        let mut pending = self
            .volume_adjustment
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *pending = pending
            .saturating_add(i32::from(steps))
            .clamp(-MAX_PENDING_VOLUME_STEPS, MAX_PENDING_VOLUME_STEPS);
    }

    pub fn take_volume_adjustment(&self) -> i32 {
        let mut pending = self
            .volume_adjustment
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut *pending)
    }
}

/// Lock-free counters consulted by the UI and foreground service. The last
/// error is only accessed from UI/control calls, never from audio playback.
pub struct SharedState {
    state: AtomicI32,
    pub playback: ArcSwapOption<PlaybackSession>,
    revision: Mutex<u64>,
    changed: Condvar,
    received_packets: AtomicU64,
    lost_packets: AtomicU64,
    late_packets: AtomicU64,
    rtt_ms: AtomicU64,
    jitter_buffer_ms: AtomicU64,
    last_error: Mutex<String>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            state: AtomicI32::new(ClientState::Idle as i32),
            playback: ArcSwapOption::const_empty(),
            revision: Mutex::new(0),
            changed: Condvar::new(),
            received_packets: AtomicU64::new(0),
            lost_packets: AtomicU64::new(0),
            late_packets: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            jitter_buffer_ms: AtomicU64::new(0),
            last_error: Mutex::new(String::new()),
        }
    }
}

impl SharedState {
    pub fn begin_connecting(&self) {
        if let Ok(mut error) = self.last_error.lock() {
            error.clear();
        }
        self.set(ClientState::Connecting);
    }

    pub fn begin_playback(&self, playback: Arc<PlaybackSession>) {
        self.received_packets.store(0, Ordering::Relaxed);
        self.lost_packets.store(0, Ordering::Relaxed);
        self.late_packets.store(0, Ordering::Relaxed);
        self.rtt_ms.store(0, Ordering::Relaxed);
        self.playback.store(Some(playback));
        self.notify_changed();
    }

    pub fn set(&self, state: ClientState) {
        let previous = self.state.swap(state as i32, Ordering::AcqRel);
        let ended = self.playback.swap(None).is_some();
        if ended || previous != state as i32 {
            self.notify_changed();
        }
    }

    pub fn set_audio_active(&self, playback: &PlaybackSession, active: bool) {
        if playback.audio_active.load(Ordering::Relaxed) != active {
            playback.audio_active.store(active, Ordering::Release);
            self.notify_changed();
        }
    }

    pub fn wait_for_update(&self, previous: u64) -> u64 {
        let revision = self
            .revision
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (revision, _) = self
            .changed
            .wait_timeout_while(revision, std::time::Duration::from_secs(30), |revision| {
                *revision == previous
            })
            .unwrap_or_else(|error| error.into_inner());
        *revision
    }

    pub fn notify_changed(&self) {
        let mut revision = self
            .revision
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *revision = revision.wrapping_add(1);
        self.changed.notify_all();
    }

    pub fn state(&self) -> ClientState {
        if self.playback.load().is_some() {
            ClientState::Connected
        } else {
            ClientState::from_raw(self.state.load(Ordering::Acquire))
        }
    }

    pub fn set_error(&self, error: &impl ToString) {
        if let Ok(mut last_error) = self.last_error.lock() {
            *last_error = error.to_string();
        }
        self.set(ClientState::Error);
    }

    pub fn last_error(&self) -> String {
        self.last_error.lock().map_or_else(
            |_| "native state lock was poisoned".to_owned(),
            |error| error.clone(),
        )
    }

    pub fn received_packets(&self) -> u64 {
        self.received_packets.load(Ordering::Relaxed)
    }

    pub fn lost_packets(&self) -> u64 {
        self.lost_packets.load(Ordering::Relaxed)
    }

    pub fn late_packets(&self) -> u64 {
        self.late_packets.load(Ordering::Relaxed)
    }

    pub fn rtt_ms(&self) -> u64 {
        self.rtt_ms.load(Ordering::Relaxed)
    }

    pub fn jitter_buffer_ms(&self) -> u64 {
        self.jitter_buffer_ms.load(Ordering::Relaxed)
    }

    pub fn set_received_packets(&self, count: u64) {
        self.received_packets.store(count, Ordering::Relaxed);
    }

    pub fn add_lost(&self, count: u64) {
        self.lost_packets.fetch_add(count, Ordering::Relaxed);
    }

    pub fn add_late(&self, count: u64) {
        self.late_packets.fetch_add(count, Ordering::Relaxed);
    }

    pub fn set_rtt_ms(&self, value: u64) {
        self.rtt_ms.store(value, Ordering::Relaxed);
    }

    pub fn set_jitter_buffer_ms(&self, value: u64) {
        self.jitter_buffer_ms.store(value, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_updates_are_observable_even_before_waiting() {
        let state = SharedState::default();
        let revision = state.wait_for_update(u64::MAX);
        let playback = Arc::new(PlaybackSession::new());
        state.begin_playback(playback.clone());
        state.set_audio_active(&playback, true);
        let connected = state.wait_for_update(revision);
        assert_ne!(connected, revision);
        assert!(playback.audio_active.load(Ordering::Acquire));
        state.set(ClientState::Connecting);
        assert_ne!(state.wait_for_update(connected), connected);
        assert!(state.playback.load().is_none());
    }
}
