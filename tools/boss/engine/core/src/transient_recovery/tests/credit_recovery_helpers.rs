use super::*;

#[test]
fn unclassified_evidence_uses_rate_limit_default_backoff() {
    let signal = classified_limit(
        &crate::driver::kiro::KiroDriver::default(),
        "unclassifiable refusal",
        100,
    );
    assert_eq!(signal.kind, ProviderLimitKind::RateLimit);
    assert_eq!(signal.reset_epoch_s, Some(400));
    assert_eq!(signal.retry_after_secs, Some(300));
    assert_eq!(signal.provider_message, "unclassifiable refusal");
}

#[test]
fn throttle_evicts_oldest_observation_instead_of_first_key() {
    let mut throttle = CreditRecoveryThrottle::default();
    assert!(throttle.log_due("z-oldest", 0));
    for index in 1..IO_THROTTLE_CAP {
        assert!(throttle.log_due(&format!("a-{index}"), index as i64));
    }
    assert!(throttle.log_due("new", 128));
    assert!(!throttle.log_due("a-1", 129));
    assert!(throttle.log_due("z-oldest", 129));
}

#[test]
fn poisoned_throttle_preserves_rate_limiting() {
    let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
    let _ = std::panic::catch_unwind(|| {
        let mut guard = throttle.lock().unwrap();
        assert!(guard.capture_due("run", 100));
        panic!("poison throttle");
    });
    assert!(!pane_capture_due(&throttle, "run", 101));
    assert!(pane_capture_due(&throttle, "run", 400));
}
