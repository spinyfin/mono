//! Serialization for on-demand and hourly retention passes.
//!
//! Each pass touches the same rows, blobs, and home directories, so an
//! operator-requested pass must not overlap any hourly pass. One
//! process-wide lock covers all five targets; the passes are short and
//! hourly, so serializing them is cheaper than reasoning about every pair.

use std::future::Future;
use tokio::sync::Mutex;

static RETENTION_PASS_LOCK: Mutex<()> = Mutex::const_new(());

/// Run `pass` while holding the engine's retention lock.
pub async fn run_serialized<T>(pass: impl Future<Output = T>) -> T {
    let _guard = RETENTION_PASS_LOCK.lock().await;
    pass.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    static MAX_ACTIVE: AtomicUsize = AtomicUsize::new(0);

    async fn pass() {
        let active = ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
        MAX_ACTIVE.fetch_max(active, Ordering::SeqCst);
        tokio::task::yield_now().await;
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn concurrent_passes_never_overlap() {
        ACTIVE.store(0, Ordering::SeqCst);
        MAX_ACTIVE.store(0, Ordering::SeqCst);
        let mut tasks = Vec::new();
        for _ in 0..8 {
            tasks.push(tokio::spawn(run_serialized(pass())));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(MAX_ACTIVE.load(Ordering::SeqCst), 1);
    }
}
