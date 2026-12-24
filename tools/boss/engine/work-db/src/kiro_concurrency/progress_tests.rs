use super::*;
use crate::test_support::open_db;

#[test]
fn routing_reports_probe_progress_and_configured_thresholds() {
    let (_dir, db) = open_db();
    db.set_bedrock_concurrency_config(BedrockConcurrencyConfig {
        max_limit: 4,
        increase_step: 2,
        step_up_min_active_secs: 120,
        step_up_min_admitted_requests: 20,
        step_up_max_throttled_bps: 1000,
        ..Default::default()
    })
    .unwrap();
    let read = || bedrock_limit_status(&db.connect().unwrap()).unwrap().unwrap();
    let fresh = read();
    assert_eq!(fresh.probe_active_secs, Some(0));
    assert_eq!(fresh.probe_admitted_requests, Some(0));
    assert_eq!(fresh.probe_throttled_attempts, Some(0));
    assert_eq!(fresh.step_up_min_active_secs, Some(120));
    assert_eq!(fresh.step_up_min_admitted_requests, Some(20));
    assert_eq!(fresh.step_up_max_throttled_bps, Some(1000));
    assert_eq!(fresh.next_limit, Some(3));

    for (active_ms, admitted, seconds, requests) in [(60_000, 10, 60, 10), (60_000, 0, 120, 10), (0, 10, 0, 0)] {
        db.observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(active_ms)
                .admitted_requests(admitted)
                .build(),
            1000,
        )
        .unwrap();
        let progress = read();
        assert_eq!(progress.probe_active_secs, Some(seconds));
        assert_eq!(progress.probe_admitted_requests, Some(requests));
    }
    assert_eq!(read().limit, 3);
    assert_eq!(read().next_limit, Some(4));
    db.set_bedrock_adaptive_concurrency(false).unwrap();
    assert!(!read().adaptive_enabled);
    assert!(read().progress_line().is_none());
}

#[test]
fn routing_explains_noisy_windows_then_observes_their_reset() {
    for throttled in [15, 16] {
        let (_dir, db) = open_db();
        db.observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(60_000)
                .admitted_requests(85)
                .throttled_attempts(throttled)
                .build(),
            1000,
        )
        .unwrap();
        let read = || bedrock_limit_status(&db.connect().unwrap()).unwrap().unwrap();
        assert!(read().progress_line().unwrap().contains("will restart"));
        db.observe_bedrock_throttle(
            &BedrockActivitySample::builder()
                .active_occupancy(1)
                .active_ms(1_740_000)
                .admitted_requests(15)
                .throttled_attempts(3)
                .build(),
            2800,
        )
        .unwrap();
        assert_eq!(read().limit, 1);
        assert_eq!(read().probe_throttled_attempts, Some(0));
        assert_eq!(read().probe_active_secs, Some(0));
    }
}

#[test]
fn routing_hides_progress_at_the_maximum() {
    let (_dir, db) = open_db();
    db.observe_bedrock_throttle(
        &BedrockActivitySample::builder()
            .active_occupancy(1)
            .active_ms(1_800_000)
            .admitted_requests(100)
            .build(),
        2800,
    )
    .unwrap();
    let status = bedrock_limit_status(&db.connect().unwrap()).unwrap().unwrap();
    assert_eq!(status.limit, status.max_limit);
    assert!(status.progress_line().is_none());
}
