use super::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Probe {
    driver: &'static str,
    calls: AtomicUsize,
    failed: bool,
}

#[async_trait]
impl DriverQuotaProbe for Probe {
    fn driver(&self) -> &'static str {
        self.driver
    }
    async fn probe(&self) -> DriverQuotaOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.failed {
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::ProbeFailed,
                reason: "transient failure".into(),
            }
        } else {
            DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading {
                used_percent: 7.0,
                window: boss_protocol::DriverQuotaWindow::Weekly,
                resets_at_epoch_s: None,
                resets_at_text: None,
                source: "test".into(),
                windows: Vec::new(),
                display_only_reason: None,
                credits: None,
            })
        }
    }
}

#[tokio::test]
async fn refresh_retries_failures_without_reprobing_recent_successes() {
    let failed = Arc::new(Probe {
        driver: "agy",
        calls: AtomicUsize::new(0),
        failed: true,
    });
    let healthy = Arc::new(Probe {
        driver: "codex",
        calls: AtomicUsize::new(0),
        failed: false,
    });
    let cache = QuotaCache::new(vec![failed.clone(), healthy.clone()]);
    cache.snapshot(false).await;
    let declined = cache.lookup(true).await;
    assert!(!declined.should_probe);
    assert_eq!(
        declined.snapshot.refresh_result.unwrap().retry_backoff,
        vec!["agy", "agy-3p"]
    );
    cache.snapshot(true).await;
    assert_eq!(failed.calls.load(Ordering::SeqCst), 1, "failure backoff must hold");
    {
        let mut state = cache.locks.state.lock().unwrap();
        for entry in &mut state.snapshot.entries {
            if entry.driver.starts_with("agy") {
                entry.observed_at_epoch_s -= 5;
            }
        }
    }
    let lookup = cache.lookup(true).await;
    assert!(lookup.should_probe);
    assert!(!lookup.snapshot.refresh_throttled);
    assert_eq!(lookup.snapshot.pending_drivers, vec!["agy", "agy-3p"]);
    let refreshed = cache.snapshot(true).await;
    assert_eq!(failed.calls.load(Ordering::SeqCst), 2);
    assert_eq!(healthy.calls.load(Ordering::SeqCst), 1);
    assert_eq!(refreshed.entries.len(), 3, "keep successful cached readings");
    assert_eq!(refreshed.refresh_result.unwrap().checked_recently, vec!["codex"]);
}

#[tokio::test]
async fn row_retry_targets_only_the_selected_provider_and_rejects_unknown_drivers() {
    let a = Arc::new(Probe {
        driver: "agy",
        calls: AtomicUsize::new(0),
        failed: true,
    });
    let b = Arc::new(Probe {
        driver: "claude",
        calls: AtomicUsize::new(0),
        failed: true,
    });
    let cache = QuotaCache::new(vec![a.clone(), b.clone()]);
    cache.snapshot_driver_with_progress(true, Some("agy-3p"), |_| {}).await;
    assert_eq!(a.calls.load(Ordering::SeqCst), 1);
    assert_eq!(b.calls.load(Ordering::SeqCst), 0);
    assert!(!cache.lookup_driver(true, Some("unknown")).await.should_probe);
}

#[tokio::test]
async fn shared_provider_retry_preserves_its_recent_successful_row() {
    let probe = Arc::new(Probe {
        driver: "agy",
        calls: AtomicUsize::new(0),
        failed: false,
    });
    let cache = QuotaCache::new(vec![probe.clone()]);
    let first = cache.snapshot(false).await;
    let healthy = first
        .entries
        .iter()
        .find(|entry| entry.driver == "agy")
        .unwrap()
        .clone();
    {
        let mut state = cache.locks.state.lock().unwrap();
        state
            .snapshot
            .entries
            .iter_mut()
            .find(|entry| entry.driver == "agy-3p")
            .unwrap()
            .observed_at_epoch_s -= 5;
    }
    let next = cache.snapshot(true).await;
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        next.entries.iter().find(|entry| entry.driver == "agy").unwrap(),
        &healthy
    );
    let result = next.refresh_result.unwrap();
    assert_eq!(result.refreshed, vec!["agy-3p"]);
    assert_eq!(result.checked_recently, vec!["agy"]);
}

struct CrashingProbe;

#[async_trait]
impl DriverQuotaProbe for CrashingProbe {
    fn driver(&self) -> &'static str {
        "claude"
    }
    async fn probe(&self) -> DriverQuotaOutcome {
        panic!("probe crashed")
    }
}

#[tokio::test]
async fn a_crashed_probe_replaces_old_success_and_respects_failure_backoff() {
    let cache = QuotaCache::new(vec![Arc::new(CrashingProbe)]);
    let old_reading = Probe {
        driver: "claude",
        calls: AtomicUsize::new(0),
        failed: false,
    }
    .probe()
    .await;
    cache
        .locks
        .state
        .lock()
        .unwrap()
        .snapshot
        .entries
        .push(DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: now_epoch_s() - 120,
            outcome: old_reading,
        });
    let snapshot = cache.snapshot(true).await;
    assert!(matches!(
        snapshot.entries[0].outcome,
        DriverQuotaOutcome::Unavailable {
            kind: DriverQuotaFailureKind::ProbeFailed,
            ..
        }
    ));
    let retry = cache.lookup(true).await;
    assert!(!retry.should_probe);
    assert_eq!(retry.snapshot.refresh_result.unwrap().retry_backoff, vec!["claude"]);
}
