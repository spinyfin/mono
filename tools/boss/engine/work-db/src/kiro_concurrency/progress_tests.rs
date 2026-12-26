use super::progress::progress_line;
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
    assert!(read().progress_line.is_none());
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
        assert!(read().progress_line.unwrap().contains("will restart"));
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
    assert!(status.progress_line.is_none());
}

fn fresh() -> BedrockConcurrencyLimit {
    BedrockConcurrencyLimit::builder()
        .limit(1)
        .max_limit(3)
        .occupancy(1)
        .adaptive_enabled(true)
        .probe_active_secs(0)
        .probe_admitted_requests(0)
        .probe_throttled_attempts(0)
        .step_up_min_active_secs(1800)
        .step_up_min_admitted_requests(100)
        .step_up_max_throttled_bps(500)
        .next_limit(2)
        .build()
}

fn line(cap: &BedrockConcurrencyLimit) -> String {
    progress_line(cap, true).unwrap()
}

#[test]
fn progress_omits_met_requirements_and_rounds_time_up() {
    let mut cap = fresh();
    assert!(line(&cap).contains("30 more active minutes and 100 more requests"));
    assert!(line(&cap).contains("Throttled so far: 0% (must stay under 5%)"));
    assert!(line(&cap).contains("Minutes and requests count only while"));
    cap.probe_active_secs = Some(1081);
    cap.probe_admitted_requests = Some(62);
    assert!(line(&cap).contains("12 more active minutes and 38 more requests"));
    cap.probe_active_secs = Some(1800);
    assert!(line(&cap).contains("38 more requests; active time requirement met"));
    cap.probe_active_secs = Some(1799);
    cap.probe_admitted_requests = Some(100);
    assert!(line(&cap).contains("1 more active minute; request requirement met"));
}

#[test]
fn throttle_boundary_uses_all_attempts_and_strict_comparison() {
    let mut cap = fresh();
    cap.probe_admitted_requests = Some(95);
    for (throttled, restarts) in [(4, false), (5, true), (6, true)] {
        cap.probe_throttled_attempts = Some(throttled);
        assert_eq!(line(&cap).contains("will restart"), restarts);
    }
    cap.step_up_max_throttled_bps = Some(1000);
    assert!(!line(&cap).contains("will restart"));
    assert!(line(&cap).contains("under 10%"));
}

#[test]
fn routing_says_progress_is_paused_while_telemetry_is_off() {
    let (_dir, db) = open_db();
    let read = || bedrock_limit_status(&db.connect().unwrap()).unwrap().unwrap();
    db.set_metadata(BEDROCK_THROTTLE_TELEMETRY_FLAG, "false").unwrap();
    let paused = read().progress_line.unwrap();
    assert!(paused.contains("paused"), "{paused}");
    assert!(!paused.contains("Next increase"), "{paused}");
    db.set_bedrock_adaptive_concurrency(false).unwrap();
    assert!(read().progress_line.is_none());
    db.set_bedrock_adaptive_concurrency(true).unwrap();
    db.set_metadata(BEDROCK_THROTTLE_TELEMETRY_FLAG, "true").unwrap();
    assert!(read().progress_line.unwrap().contains("Next increase"));
}

fn stored_window(db: &WorkDb, active_ms: u64, admitted: u64, throttled: u64) {
    let state = StoredBedrockLimit {
        limit: 1,
        probe: BedrockProbeWindow {
            probe_active_ms: active_ms,
            probe_admitted_requests: admitted,
            probe_throttled_attempts: throttled,
        },
        ..StoredBedrockLimit::default()
    };
    store_bedrock_state(&db.connect().unwrap(), &state).unwrap();
}

fn observe(db: &WorkDb, active_ms: u64, admitted: u64) -> BedrockThrottleUpdate {
    db.observe_bedrock_throttle(
        &BedrockActivitySample::builder()
            .active_occupancy(1)
            .active_ms(active_ms)
            .admitted_requests(admitted)
            .build(),
        1000,
    )
    .unwrap()
}

#[test]
fn a_stored_window_with_time_but_no_requests_is_not_credited() {
    let log = crate::test_support::log_capture::install();
    let (_dir, db) = open_db();
    // An odd number of seconds, because the captured log is shared.
    stored_window(&db, 1_913_000, 0, 0);
    let read = || bedrock_limit_status(&db.connect().unwrap()).unwrap().unwrap();
    assert_eq!(read().probe_active_secs, Some(0));

    // The requests alone no longer raise the limit; the time must be earned too.
    let requests_only = observe(&db, 60_000, 100);
    assert!(!requests_only.limit_changed);
    assert_eq!(requests_only.status.probe_active_secs, 60);
    assert_eq!(requests_only.status.probe_admitted_requests, 100);
    assert!(observe(&db, 1_740_000, 1).limit_changed);

    let log = String::from_utf8_lossy(&log.lock()).into_owned();
    let resets: Vec<_> = log.lines().filter(|line| line.contains("active_secs=1913")).collect();
    assert_eq!(resets.len(), 1, "{resets:?}");
    assert!(resets[0].contains("INFO"), "{resets:?}");
    assert!(resets[0].contains("Bedrock step-up window reset"), "{resets:?}");
    assert!(resets[0].contains("active time but no requests"), "{resets:?}");
}

#[test]
fn a_stored_window_with_requests_carries_over() {
    let (_dir, db) = open_db();
    stored_window(&db, 1_200_000, 60, 1);
    let status = observe(&db, 60_000, 5).status;
    assert_eq!((status.probe_active_secs, status.probe_admitted_requests), (1_260, 65));
}

#[test]
fn time_without_requests_never_starts_a_window() {
    let (_dir, db) = open_db();
    assert_eq!(observe(&db, 1_800_000, 0).status.probe_active_secs, 0);
    assert!(!observe(&db, 0, 100).limit_changed);
}

#[test]
fn every_reset_and_completed_window_is_logged_with_its_counts_and_decision() {
    let log = crate::test_support::log_capture::install();
    let (_dir, db) = open_db();
    stored_window(&db, 611_000, 7, 0);
    db.observe_bedrock_throttle(
        &BedrockActivitySample::builder()
            .active_occupancy(1)
            .storm_active(true)
            .storm_evidence("a request hit 5 consecutive HTTP 429s")
            .build(),
        1000,
    )
    .unwrap();
    stored_window(&db, 1_800_000, 173, 31);
    assert!(!observe(&db, 1_000, 0).limit_changed);
    stored_window(&db, 1_799_000, 211, 0);
    assert!(observe(&db, 18_000, 1).limit_changed);
    let log = String::from_utf8_lossy(&log.lock()).into_owned();
    for (counts, expected_msg, detail) in [
        (
            "active_secs=611 admitted_requests=7",
            "Bedrock step-up window reset",
            "a throttling signal arrived",
        ),
        (
            "active_secs=1801 admitted_requests=173 throttled_attempts=31",
            "Bedrock step-up window completed",
            "too many requests throttled",
        ),
        (
            "active_secs=1817 admitted_requests=212 throttled_attempts=0",
            "Bedrock step-up window completed",
            "raised the limit",
        ),
    ] {
        let line = log.lines().find(|line| line.contains(counts)).expect(counts);
        assert!(
            line.contains("INFO") && line.contains(expected_msg) && line.contains(detail),
            "{line}"
        );
    }
}

#[test]
fn disabling_request_confirmation_preserves_and_accumulates_time_only_windows() {
    let (_dir, db) = open_db();
    db.set_metadata(boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG, "false")
        .unwrap();
    stored_window(&db, 1_200_000, 0, 0);
    assert_eq!(db.bedrock_concurrency_status().unwrap().probe_active_secs, 1200);
    assert_eq!(observe(&db, 600_000, 0).status.probe_active_secs, 1800);
    assert!(observe(&db, 0, 100).limit_changed);
    db.set_metadata(boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG, "true")
        .unwrap();
    assert_eq!(observe(&db, 600_000, 0).status.probe_active_secs, 0);
}
