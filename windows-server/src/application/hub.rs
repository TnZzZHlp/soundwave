use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

use anyhow::Context;
use crossbeam_channel::bounded;
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    audio::{PcmBlock, capture::spawn_loopback_capture, transmission::AudioTransmissionGate},
    network::server::FRAME_QUEUE_CAPACITY,
};

/// Blocks buffered for receivers between capture and their send tasks.
///
/// Eight blocks are 80 ms: enough that brief scheduler or UI stalls do not drop
/// audio blocks, while a genuinely stalled receiver still skips old audio via
/// `Lagged` rather than growing delay unbounded.
const CAPTURE_BROADCAST_CAPACITY: usize = 8;

/// One shared WASAPI capture feeding every connected receiver.
///
/// Capture is reference counted: the first subscriber starts the WASAPI thread
/// and the last unsubscribe stops and joins it. All receivers therefore share a
/// single sample timeline, which keeps sequence numbers and timestamps
/// comparable across peers and avoids running one capture thread per phone.
#[derive(Clone)]
pub struct CaptureHub {
    inner: Arc<HubInner>,
}

/// Starts one capture run and returns its handle. Production code uses WASAPI;
/// tests substitute a fake source to exercise the refcount without a device.
type CaptureStarter = dyn Fn() -> anyhow::Result<CaptureHandle> + Send + Sync;

struct HubInner {
    state: Mutex<HubState>,
    dropped_blocks: Arc<AtomicU64>,
    start_capture: Box<CaptureStarter>,
}

#[derive(Default)]
struct HubState {
    capture: Option<CaptureHandle>,
    subscribers: usize,
}

pub struct CaptureHandle {
    stop: CancellationToken,
    thread: JoinHandle<Result<(), crate::audio::capture::AudioError>>,
    publisher: Option<JoinHandle<()>>,
    blocks: broadcast::Sender<Arc<PcmBlock>>,
}

impl CaptureHub {
    /// Creates a hub that starts WASAPI capture on the first subscription.
    pub fn new(transmission: AudioTransmissionGate) -> Self {
        let dropped_blocks = Arc::new(AtomicU64::new(0));
        let starter_dropped = dropped_blocks.clone();
        let starter_transmission = transmission.clone();
        Self::with_starter(dropped_blocks, move || {
            start_wasapi_capture(starter_dropped.clone(), starter_transmission.clone())
        })
    }

    fn with_starter(
        dropped_blocks: Arc<AtomicU64>,
        start_capture: impl Fn() -> anyhow::Result<CaptureHandle> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(HubInner {
                state: Mutex::new(HubState::default()),
                dropped_blocks,
                start_capture: Box::new(start_capture),
            }),
        }
    }

    /// Subscribes a receiver, starting the shared capture on the first
    /// subscription. The returned receiver yields every captured block; a slow
    /// consumer reports `Lagged` instead of blocking capture.
    pub async fn subscribe(
        &self,
    ) -> anyhow::Result<(broadcast::Receiver<Arc<PcmBlock>>, CancellationToken)> {
        let mut state = self.inner.state.lock().await;
        if state.capture.is_none() {
            state.capture = Some((self.inner.start_capture)()?);
            info!("started shared WASAPI capture for the first receiver");
        }
        let capture = state
            .capture
            .as_ref()
            .context("shared capture was not started")?;
        anyhow::ensure!(
            state.subscribers == 0 || !capture.stop.is_cancelled(),
            "shared capture is stopping"
        );
        let subscription = (capture.blocks.subscribe(), capture.stop.clone());
        state.subscribers += 1;
        Ok(subscription)
    }

    /// Drops one subscription, stopping and joining capture when the last
    /// receiver leaves.
    pub async fn unsubscribe(&self) {
        let mut state = self.inner.state.lock().await;
        state.subscribers -= 1;
        if state.subscribers > 0 {
            return;
        }
        let Some(capture) = state.capture.take() else {
            return;
        };

        capture.stop.cancel();
        // Joining the WASAPI thread blocks until its 50 ms event wait returns,
        // so keep it off the async runtime workers.
        let joined = tokio::task::spawn_blocking(move || Self::join_capture(capture)).await;
        match joined {
            Ok(Err(error)) => warn!(%error, "shared WASAPI capture ended with an error"),
            Err(error) => warn!(%error, "shared capture join task panicked"),
            Ok(Ok(())) => info!("stopped shared WASAPI capture after the last receiver left"),
        }
    }

    /// Reports capture queue drops observed while feeding subscribers.
    pub fn dropped_blocks(&self) -> u64 {
        self.inner.dropped_blocks.load(Ordering::Relaxed)
    }

    fn join_capture(capture: CaptureHandle) -> anyhow::Result<()> {
        let result = capture.thread.join();
        if let Some(publisher) = capture.publisher {
            publisher
                .join()
                .map_err(|_| anyhow::anyhow!("WASAPI capture fan-out thread panicked"))?;
        }
        result
            .map_err(|_| anyhow::anyhow!("WASAPI capture thread panicked"))?
            .map_err(|error| anyhow::anyhow!(error))
    }
}

impl Drop for HubInner {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        if let Some(capture) = state.capture.take() {
            capture.stop.cancel();
            let _ = CaptureHub::join_capture(capture);
        }
    }
}

/// Starts the real WASAPI capture thread plus the thread that republishes its
/// 10 ms blocks to every subscribed receiver.
fn start_wasapi_capture(
    dropped_blocks: Arc<AtomicU64>,
    transmission: AudioTransmissionGate,
) -> anyhow::Result<CaptureHandle> {
    let (blocks, _) = broadcast::channel(CAPTURE_BROADCAST_CAPACITY);
    let (sender, receiver) = bounded(FRAME_QUEUE_CAPACITY);
    let stop = CancellationToken::new();
    let thread = spawn_loopback_capture(
        sender,
        receiver.clone(),
        stop.clone(),
        dropped_blocks,
        transmission,
    )
    .context("could not start WASAPI loopback thread")?;

    let publisher_stop = stop.clone();
    let publish = blocks.clone();
    let publisher = thread::Builder::new()
        .name("capture-fanout".to_owned())
        .spawn(move || {
            let _cancel_on_exit = publisher_stop.clone().drop_guard();
            let mut reusable = None;
            while !publisher_stop.is_cancelled() {
                let Ok(block) = receiver.recv() else {
                    break;
                };
                let shared = if let Some(shared) = &mut reusable
                    && let Some(previous) = Arc::get_mut(shared)
                {
                    *previous = block;
                    shared
                } else {
                    reusable.insert(Arc::new(block))
                };
                let _ = publish.send(Arc::clone(shared));
            }
            debug!("capture fan-out thread stopped");
        });
    match publisher {
        Ok(publisher) => Ok(CaptureHandle {
            stop,
            thread,
            publisher: Some(publisher),
            blocks,
        }),
        Err(error) => {
            stop.cancel();
            let _ = thread.join();
            Err(error).context("could not start capture fan-out thread")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::atomic::AtomicUsize, time::Duration};

    /// A capture handle whose "capture thread" only records that it was
    /// stopped, so refcount behaviour is testable without a WASAPI device.
    fn fake_capture(
        starts: Arc<AtomicUsize>,
        blocks: broadcast::Sender<Arc<PcmBlock>>,
    ) -> CaptureHandle {
        starts.fetch_add(1, Ordering::Relaxed);
        let stop = CancellationToken::new();
        let thread_stop = stop.clone();
        let thread = thread::spawn(move || {
            while !thread_stop.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        });
        CaptureHandle {
            stop,
            thread,
            publisher: None,
            blocks,
        }
    }

    #[tokio::test]
    async fn reconnecting_receiver_keeps_capture_running_for_the_other_receiver() {
        let starts = Arc::new(AtomicUsize::new(0));
        let starter_count = starts.clone();
        let hub = CaptureHub::with_starter(Arc::new(AtomicU64::new(0)), move || {
            let (blocks, _) = broadcast::channel(2);
            Ok(fake_capture(starter_count.clone(), blocks))
        });
        let (mut first, stop) = hub.subscribe().await.unwrap();
        let second_hub = hub.clone();
        let (second, _) = second_hub.subscribe().await.unwrap();
        let blocks = hub
            .inner
            .state
            .lock()
            .await
            .capture
            .as_ref()
            .unwrap()
            .blocks
            .clone();

        drop(second);
        second_hub.unsubscribe().await;
        drop(second_hub);
        assert!(!stop.is_cancelled());

        let reconnected_hub = hub.clone();
        let (mut reconnected, _) = reconnected_hub.subscribe().await.unwrap();
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        blocks
            .send(Arc::new(PcmBlock {
                timestamp: 42,
                is_silent: false,
                samples: [1; PcmBlock::SAMPLE_COUNT],
            }))
            .unwrap();
        assert_eq!(first.try_recv().unwrap().timestamp, 42);
        assert_eq!(reconnected.try_recv().unwrap().timestamp, 42);

        drop(reconnected);
        reconnected_hub.unsubscribe().await;
        drop(reconnected_hub);
        assert!(!stop.is_cancelled());
        drop(first);
        hub.unsubscribe().await;
        assert!(stop.is_cancelled());
    }

    #[tokio::test]
    async fn failed_capture_notifies_all_receivers_and_next_subscription_restarts_it() {
        let starts = Arc::new(AtomicUsize::new(0));
        let starter_count = starts.clone();
        let hub = CaptureHub::with_starter(Arc::new(AtomicU64::new(0)), move || {
            let (blocks, _) = broadcast::channel(2);
            Ok(fake_capture(starter_count.clone(), blocks))
        });
        let (first, stopped) = hub.subscribe().await.unwrap();
        let (second, second_stopped) = hub.subscribe().await.unwrap();
        stopped.cancel();
        assert!(second_stopped.is_cancelled());
        assert!(hub.subscribe().await.is_err());
        drop(first);
        hub.unsubscribe().await;
        drop(second);
        hub.unsubscribe().await;

        let (reconnected, stopped) = hub.subscribe().await.unwrap();
        assert!(!stopped.is_cancelled());
        assert_eq!(starts.load(Ordering::Relaxed), 2);
        drop(reconnected);
        hub.unsubscribe().await;
    }

    #[tokio::test]
    async fn capture_starts_once_for_overlapping_receivers_and_stops_after_the_last() {
        let starts = Arc::new(AtomicUsize::new(0));
        let starter_count = starts.clone();
        let hub = CaptureHub::with_starter(Arc::new(AtomicU64::new(0)), move || {
            let (blocks, _) = broadcast::channel(2);
            Ok(fake_capture(starter_count.clone(), blocks))
        });

        let (first, _) = hub.subscribe().await.unwrap();
        let (second, _) = hub.subscribe().await.unwrap();
        assert_eq!(
            starts.load(Ordering::Relaxed),
            1,
            "a second receiver must not start another capture"
        );
        drop(first);

        hub.unsubscribe().await;
        assert_eq!(
            starts.load(Ordering::Relaxed),
            1,
            "capture keeps running while a receiver remains"
        );

        drop(second);
        hub.unsubscribe().await;
        assert!(
            hub.inner.state.lock().await.capture.is_none(),
            "capture stopped after the last receiver"
        );
    }
}

#[cfg(test)]
mod broadcast_tests {
    use super::*;
    use std::time::Duration;

    fn block(timestamp: u64) -> PcmBlock {
        PcmBlock {
            timestamp,
            is_silent: true,
            samples: [0; PcmBlock::SAMPLE_COUNT],
        }
    }

    #[test]
    fn lagging_receiver_skips_old_blocks_without_slowing_the_others() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (blocks, _) = broadcast::channel(CAPTURE_BROADCAST_CAPACITY);
            let mut fast = blocks.subscribe();
            let mut slow = blocks.subscribe();

            let total_blocks = (CAPTURE_BROADCAST_CAPACITY + 4) as u64;
            for timestamp in 0..total_blocks {
                blocks.send(Arc::new(block(timestamp))).unwrap();
                // The healthy receiver keeps pace with capture.
                assert_eq!(fast.recv().await.unwrap().timestamp, timestamp);
            }

            // The stalled receiver never blocked capture: it reports the blocks
            // it missed and resumes at the newest one.
            let pending = tokio::time::timeout(Duration::from_millis(10), fast.recv()).await;
            assert!(
                pending.is_err(),
                "no extra block is pending for the fast receiver"
            );

            // The stalled receiver reports the blocks it fell behind on and
            // then resumes from the oldest block still buffered, so its
            // staleness stays bounded by the channel capacity.
            match slow.recv().await {
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    assert_eq!(skipped, 4, "skips exactly the blocks it fell behind on");
                }
                other => panic!("expected a lag report, got {other:?}"),
            }
            assert_eq!(slow.recv().await.unwrap().timestamp, 4);
            assert_eq!(slow.recv().await.unwrap().timestamp, 5);
        });
    }
}
