//! Test-only counters for rows read from the quota and finished-run history.
//!
//! The shadow decision signature path runs on the calling thread while the
//! shadow worker runs on its own thread, so these counters are process-wide
//! rather than thread-local.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Rows read from quota and finished-run history.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLoadCounts {
    pub quota_samples_read: usize,
    pub finished_runs_read: usize,
}

static QUOTA_SAMPLES_READ: AtomicUsize = AtomicUsize::new(0);
static FINISHED_RUNS_READ: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn record_quota_samples_read(count: usize) {
    if count > 0 {
        QUOTA_SAMPLES_READ.fetch_add(count, Ordering::Relaxed);
    }
}

pub(crate) fn record_finished_runs_read(count: usize) {
    if count > 0 {
        FINISHED_RUNS_READ.fetch_add(count, Ordering::Relaxed);
    }
}

/// Reset the history read counters to zero.
#[doc(hidden)]
pub fn reset_history_load_counts() {
    QUOTA_SAMPLES_READ.store(0, Ordering::Relaxed);
    FINISHED_RUNS_READ.store(0, Ordering::Relaxed);
}

/// Rows read from quota and finished-run history since the last reset.
#[doc(hidden)]
pub fn history_load_counts() -> HistoryLoadCounts {
    HistoryLoadCounts {
        quota_samples_read: QUOTA_SAMPLES_READ.load(Ordering::Relaxed),
        finished_runs_read: FINISHED_RUNS_READ.load(Ordering::Relaxed),
    }
}
