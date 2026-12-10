//! Lock-free single-flight state for queued-dispatch republish bursts: at
//! most one pass runs and one trailing pass is remembered.

use std::sync::Weak;
use std::sync::atomic::{AtomicU8, Ordering};

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const DIRTY: u8 = 2;

#[derive(Default)]
pub(super) struct RepublishCoalescer(AtomicU8);

impl RepublishCoalescer {
    /// Record a request. Returns `true` when the caller must start a pass
    /// (IDLE -> RUNNING); otherwise a pass is in flight and is marked DIRTY
    /// so it reruns once.
    pub(super) fn request(&self) -> bool {
        loop {
            match self.0.load(Ordering::Acquire) {
                IDLE => {
                    if self
                        .0
                        .compare_exchange(IDLE, RUNNING, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        return true;
                    }
                }
                RUNNING => {
                    if self
                        .0
                        .compare_exchange(RUNNING, DIRTY, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }

    /// Consume requests accumulated while waiting, immediately before reading
    /// fresh state. Requests after this point require a trailing pass.
    pub(super) fn begin_pass(&self) {
        self.0.store(RUNNING, Ordering::Release);
    }

    /// A pass finished. Returns `true` when another request arrived during
    /// it and the caller must run exactly one more pass (state stays
    /// RUNNING); `false` means the state returned to IDLE.
    pub(super) fn finish_pass(&self) -> bool {
        if self
            .0
            .compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return false;
        }
        self.0.store(RUNNING, Ordering::Release);
        true
    }

    /// Return to IDLE unconditionally, for a pass that ended without
    /// reaching [`Self::finish_pass`] (panic, dropped future, no runtime).
    pub(super) fn reset(&self) {
        self.0.store(IDLE, Ordering::Release);
    }
}

/// Reopens the coalescer when a pass ends without reaching
/// [`RepublishCoalescer::finish_pass`]: a panic, the owner being gone, or the
/// future being dropped, including before its first poll. Build it
/// synchronously, before the pass is spawned, so the future owns it from the
/// moment the state moved to RUNNING.
pub(super) struct ReopenOnDrop<S> {
    owner: Weak<S>,
    coalescer: fn(&S) -> &RepublishCoalescer,
    armed: bool,
}

impl<S> ReopenOnDrop<S> {
    pub(super) fn armed(owner: Weak<S>, coalescer: fn(&S) -> &RepublishCoalescer) -> Self {
        Self {
            owner,
            coalescer,
            armed: true,
        }
    }

    /// The pass reached IDLE through `finish_pass`; do nothing on drop.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<S> Drop for ReopenOnDrop<S> {
    fn drop(&mut self) {
        if self.armed
            && let Some(owner) = self.owner.upgrade()
        {
            (self.coalescer)(&owner).reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_request_starts_a_pass() {
        let c = RepublishCoalescer::default();
        assert!(c.request());
    }

    #[test]
    fn requests_while_running_mark_dirty_without_spawning() {
        let c = RepublishCoalescer::default();
        assert!(c.request());
        assert!(!c.request());
        assert!(!c.request());
    }

    #[test]
    fn finishing_dirty_reruns_exactly_once() {
        let c = RepublishCoalescer::default();
        assert!(c.request());
        assert!(!c.request());
        assert!(!c.request());
        assert!(c.finish_pass(), "one trailing pass");
        assert!(!c.finish_pass(), "no second trailing pass");
        assert!(c.request(), "idle again");
    }

    #[test]
    fn finishing_running_returns_to_idle() {
        let c = RepublishCoalescer::default();
        assert!(c.request());
        assert!(!c.finish_pass());
        assert!(c.request());
    }

    #[test]
    fn begin_pass_consumes_waiting_requests_but_keeps_later_requests() {
        let c = RepublishCoalescer::default();
        assert!(c.request());
        assert!(!c.request());
        c.begin_pass();
        assert!(!c.finish_pass(), "waiting requests were covered by the build");
        assert!(c.request());
        c.begin_pass();
        assert!(!c.request());
        assert!(c.finish_pass(), "a request after the read needs a trailing build");
        assert!(!c.finish_pass());
    }

    #[test]
    fn reset_reopens_a_stuck_running_state() {
        let c = RepublishCoalescer::default();
        assert!(c.request());
        assert!(!c.request());
        c.reset();
        assert!(c.request());
    }

    struct Owner(RepublishCoalescer);

    #[test]
    fn future_dropped_before_first_poll_reopens_the_coalescer() {
        let owner = std::sync::Arc::new(Owner(RepublishCoalescer::default()));
        assert!(owner.0.request());
        // Mirrors the spawn site: the guard is built before the future and
        // moved into it, so dropping the never-polled future still resets.
        let mut guard = ReopenOnDrop::armed(std::sync::Arc::downgrade(&owner), |o: &Owner| &o.0);
        let fut = async move {
            guard.disarm();
        };
        assert!(!owner.0.request(), "stuck RUNNING until the guard drops");
        drop(fut);
        assert!(owner.0.request(), "a new pass can start after the drop");
    }

    #[test]
    fn disarmed_guard_leaves_state_alone() {
        let owner = std::sync::Arc::new(Owner(RepublishCoalescer::default()));
        assert!(owner.0.request());
        let mut guard = ReopenOnDrop::armed(std::sync::Arc::downgrade(&owner), |o: &Owner| &o.0);
        assert!(!owner.0.finish_pass());
        guard.disarm();
        drop(guard);
        assert!(owner.0.request());
        assert!(!owner.0.request(), "disarmed drop did not reset a running pass");
    }
}
