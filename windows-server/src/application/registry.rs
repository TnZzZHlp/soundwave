use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    sync::{Arc, Mutex, MutexGuard},
};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use audio_stream_protocol::{ControlMessage, DeviceStatus, VolumePurpose};

static NEXT_REQUEST: AtomicU32 = AtomicU32::new(1);

#[derive(Clone)]
pub struct ReceiverSnapshot {
    pub id: u64,
    pub peer: SocketAddr,
    pub device: Option<DeviceStatus>,
}

/// Receiver count above which consumer Wi-Fi airtime is likely to degrade.
///
/// This is a diagnostic threshold, not a connection limit: every receiver has
/// independent congestion control, so the server never rejects a peer because
/// of it.
pub const AIRTIME_WARNING_RECEIVERS: usize = 4;

/// Tracks connected receivers and dispatches per-device control messages.
#[derive(Clone, Default)]
pub struct ReceiverRegistry {
    inner: Arc<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    state: Mutex<RegistryState>,
    version: AtomicU64,
}

#[derive(Default)]
struct RegistryState {
    next_id: u64,
    receivers: BTreeMap<u64, Receiver>,
    airtime_warned: bool,
}

struct Receiver {
    peer: SocketAddr,
    controls: mpsc::Sender<ControlMessage>,
    reconnect: Option<Reconnect>,
    device: Option<DeviceStatus>,
    replies: BTreeMap<u32, DeviceStatus>,
    playback: Arc<AtomicBool>,
}

pub struct Reconnect {
    pub token: [u8; 16],
    pub attempt: u64,
    pub stop: CancellationToken,
}

/// A registered receiver; dropping it removes the receiver from the registry.
pub struct ReceiverGuard {
    registry: ReceiverRegistry,
    id: u64,
}

impl ReceiverRegistry {
    pub fn register_session(
        &self,
        peer: SocketAddr,
        controls: mpsc::Sender<ControlMessage>,
        reconnect: Option<Reconnect>,
    ) -> anyhow::Result<ReceiverGuard> {
        let (id, count) = {
            let mut state = self.lock();
            if let Some(next) = &reconnect
                && let Some((&old_id, old)) = state.receivers.iter().find_map(|(id, receiver)| {
                    receiver
                        .reconnect
                        .as_ref()
                        .filter(|old| old.token == next.token)
                        .map(|old| (id, old))
                })
            {
                anyhow::ensure!(
                    next.attempt > old.attempt,
                    "obsolete receiver connection attempt"
                );
                old.stop.cancel();
                if let Some(old) = state.receivers.remove(&old_id) {
                    old.playback.store(false, Ordering::Release);
                }
            }
            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            state.receivers.insert(
                id,
                Receiver {
                    peer,
                    controls,
                    reconnect,
                    device: None,
                    replies: BTreeMap::new(),
                    playback: Arc::new(AtomicBool::new(true)),
                },
            );
            self.inner.version.fetch_add(1, Ordering::Release);
            (id, state.receivers.len())
        };

        info!(%peer, receivers = count, "receiver joined");
        let warn_airtime = {
            let mut state = self.lock();
            if count > AIRTIME_WARNING_RECEIVERS && !state.airtime_warned {
                state.airtime_warned = true;
                true
            } else {
                false
            }
        };
        if warn_airtime {
            warn!(
                receivers = count,
                "streaming to more than {AIRTIME_WARNING_RECEIVERS} receivers; \
                 every receiver costs another copy of the same PCM stream over Wi-Fi"
            );
        }

        Ok(ReceiverGuard {
            registry: self.clone(),
            id,
        })
    }

    pub fn version(&self) -> u64 {
        self.inner.version.load(Ordering::Acquire)
    }

    pub fn snapshots(&self) -> Vec<ReceiverSnapshot> {
        self.lock()
            .receivers
            .iter()
            .map(|(&id, r)| ReceiverSnapshot {
                id,
                peer: r.peer,
                device: r.device.clone(),
            })
            .collect()
    }

    pub fn playback_gate(&self, id: u64) -> Arc<AtomicBool> {
        self.lock()
            .receivers
            .get(&id)
            .map(|r| r.playback.clone())
            .unwrap_or_default()
    }

    pub fn send(&self, id: u64, message: ControlMessage) -> anyhow::Result<()> {
        let controls = self
            .lock()
            .receivers
            .get(&id)
            .map(|r| r.controls.clone())
            .ok_or_else(|| anyhow::anyhow!("设备已断开连接"))?;
        controls
            .try_send(message)
            .map_err(|e| anyhow::anyhow!("无法发送设备控制命令：{e}"))
    }

    pub fn request(&self, id: u64, index: Option<u16>) -> anyhow::Result<u32> {
        let request_id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed).max(1);
        let message = match index {
            Some(index) => ControlMessage::SetVolume {
                request_id,
                index,
                purpose: VolumePurpose::User,
            },
            None => ControlMessage::QueryDevice { request_id },
        };
        self.send(id, message)?;
        Ok(request_id)
    }

    pub fn take_reply(&self, id: u64, request_id: u32) -> Option<DeviceStatus> {
        self.lock()
            .receivers
            .get_mut(&id)?
            .replies
            .remove(&request_id)
    }

    pub fn update_device(&self, id: u64, mut status: DeviceStatus) {
        if status.minimum > status.maximum
            || status.volume > status.maximum
            || status.volume < status.minimum
            || status.maximum > 512
        {
            return;
        }
        status.name = status
            .name
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect();
        status.device_id = status
            .device_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(80)
            .collect();
        let mut state = self.lock();
        if let Some(receiver) = state.receivers.get_mut(&id) {
            if let Some(previous) = &mut receiver.device {
                previous.request_id = status.request_id;
            }
            if receiver.device.as_ref() != Some(&status) {
                receiver.device = Some(status.clone());
                self.inner.version.fetch_add(1, Ordering::Release);
            }
            if status.request_id != 0 {
                if receiver.replies.len() >= 32
                    && let Some(oldest) = receiver.replies.keys().next().copied()
                {
                    receiver.replies.remove(&oldest);
                }
                receiver.replies.insert(status.request_id, status);
            }
        }
    }

    fn remove(&self, id: u64) {
        let (removed, count) = {
            let mut state = self.lock();
            let removed = state.receivers.remove(&id);
            if let Some(receiver) = &removed {
                receiver.playback.store(false, Ordering::Release);
                self.inner.version.fetch_add(1, Ordering::Release);
            }
            if state.receivers.len() <= AIRTIME_WARNING_RECEIVERS {
                state.airtime_warned = false;
            }
            (removed, state.receivers.len())
        };
        if let Some(receiver) = removed {
            info!(peer = %receiver.peer, receivers = count, "receiver left");
        }
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

impl ReceiverGuard {
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for ReceiverGuard {
    fn drop(&mut self) {
        self.registry.remove(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_attempt_replaces_stale_session() {
        let registry = ReceiverRegistry::default();
        let token = [3; 16];
        let old_stop = CancellationToken::new();
        let (old_tx, _old_rx) = mpsc::channel(16);
        let old = registry
            .register_session(
                "192.0.2.10:1001".parse().unwrap(),
                old_tx,
                Some(Reconnect {
                    token,
                    attempt: 0,
                    stop: old_stop.clone(),
                }),
            )
            .unwrap();
        let old_gate = registry.playback_gate(old.id());
        assert!(old_gate.load(Ordering::Acquire));

        let new_stop = CancellationToken::new();
        let (new_tx, _new_rx) = mpsc::channel(16);
        let new = registry
            .register_session(
                "192.0.2.10:1002".parse().unwrap(),
                new_tx.clone(),
                Some(Reconnect {
                    token,
                    attempt: 1,
                    stop: new_stop.clone(),
                }),
            )
            .unwrap();
        assert!(old_stop.is_cancelled());
        assert!(!old_gate.load(Ordering::Acquire));
        assert!(registry.playback_gate(new.id()).load(Ordering::Acquire));
        assert!(
            registry
                .register_session(
                    "192.0.2.10:1003".parse().unwrap(),
                    new_tx,
                    Some(Reconnect {
                        token,
                        attempt: 0,
                        stop: CancellationToken::new()
                    })
                )
                .is_err()
        );
        drop(old);

        assert!(!new_stop.is_cancelled());
        let receivers = registry.snapshots();
        assert_eq!(receivers.len(), 1);
        assert_eq!(receivers[0].id, new.id());
        assert!(registry.playback_gate(new.id()).load(Ordering::Acquire));
    }
}
