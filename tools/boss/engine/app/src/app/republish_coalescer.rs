//! Lock-free single-flight state for queued-dispatch republish bursts: at
//! most one pass runs and one trailing pass is remembered.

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
    fn reset_reopens_a_stuck_running_state() {
        let c = RepublishCoalescer::default();
        assert!(c.request());
        assert!(!c.request());
        c.reset();
        assert!(c.request());
    }
}
