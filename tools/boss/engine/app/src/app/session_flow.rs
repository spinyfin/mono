//! Queue flow control shared with the app socket writer.
use super::*;
use boss_frame_lanes::BulkFlow;
use std::sync::OnceLock;
use std::time::Duration;

/// Longest the app can hold the bulk lane with one request. The app releases
/// it once it has decoded half its backlog, 64 MiB, which takes it about 5 to
/// 10 s. If the release never comes, writing resumes and the per-write timeout
/// deals with an app that has stopped reading.
pub const MAX_BULK_HOLD: Duration = Duration::from_secs(30);

/// Whether this session interleaves its frames.
#[derive(Default)]
pub struct Interleave(OnceLock<Box<dyn Fn() -> bool + Send + Sync>>);

impl Interleave {
    /// The client can read interleaved frames.
    pub fn negotiate(&self, enabled: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.0.set(Box::new(enabled));
    }

    /// Read for every frame, so turning the flag off applies to a connection
    /// that is already open.
    pub fn active(&self) -> bool {
        self.0.get().is_some_and(|enabled| enabled())
    }
}

/// The app's request to pause the bulk lane while it decodes a backlog.
#[derive(Default)]
pub struct BulkHold {
    pub until: Option<tokio::time::Instant>,
    /// The request reader is waiting for queue room, so it cannot read the
    /// app's release. Holding the lane then would deadlock the session.
    pub reader_blocked: bool,
}

impl BulkHold {
    /// How much longer the bulk lane must wait, or `None` if it may proceed.
    pub fn remaining(&self, closed: bool) -> Option<Duration> {
        let remaining = self.until?.checked_duration_since(tokio::time::Instant::now())?;
        (!closed && !self.reader_blocked && !remaining.is_zero()).then_some(remaining)
    }
}

impl SessionSink {
    pub fn set_bulk_flow(&self, flow: BulkFlow) {
        // Only an interleaving session has an ordered lane to hold.
        if !self.interleave.active() {
            return;
        }
        self.queue.lock().expect("session queue lock poisoned").bulk_hold.until = match flow {
            BulkFlow::Hold => Some(tokio::time::Instant::now() + MAX_BULK_HOLD),
            BulkFlow::Release => None,
        };
        self.wakers.writer.notify_one();
    }

    pub fn bulk_hold_remaining(&self) -> Option<Duration> {
        let queue = self.queue.lock().expect("session queue lock poisoned");
        queue.bulk_hold.remaining(queue.closed)
    }

    pub fn next_overtaking(&self) -> Option<FrontendEventEnvelope> {
        let envelope = self
            .queue
            .lock()
            .expect("session queue lock poisoned")
            .pop_overtaking()?;
        self.wakers.drained.notify_one();
        Some(envelope)
    }

    /// Resolves once an overtaking frame is queued.
    pub async fn overtaking_ready(&self) {
        self.writer_wakeup(SessionQueue::has_overtaking).await;
    }

    /// Wait until `ready` holds, checking again whenever the queue changes.
    pub async fn writer_wakeup(&self, ready: impl Fn(&SessionQueue) -> bool) {
        loop {
            let notified = self.wakers.writer.notified();
            if ready(&self.queue.lock().expect("session queue lock poisoned")) {
                return;
            }
            notified.await;
        }
    }
}
