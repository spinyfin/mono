use std::io::Write;

use super::*;

const NOW: i64 = 1_800_000_000_000;

fn event_line(ts_ms: i64, status: u16, streak: u32, backoff_ms: u64, id: &str) -> String {
    format!(
        "{{\"ts_ms\":{ts_ms},\"status\":{status},\"attempt\":{},\"streak\":{streak},\"backoff_ms\":{backoff_ms},\"x-amzn-requestid\":\"{id}\"}}\n",
        streak.saturating_sub(1)
    )
}

struct Sidecar {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Sidecar {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::driver::THROTTLE_EVENTS_FILE);
        Self { _dir: dir, path }
    }

    fn append(&self, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }
}

fn monitor_for(sidecar: &Sidecar) -> BedrockThrottleMonitor {
    let monitor = BedrockThrottleMonitor::new();
    monitor.sync_runs(&[("run-1".to_owned(), sidecar.path.clone())]);
    monitor
}

fn retry_for(retries: &[(String, Option<ActiveRetry>)]) -> Option<ActiveRetry> {
    retries
        .iter()
        .find(|(id, _)| id == "run-1")
        .and_then(|(_, retry)| *retry)
}

#[test]
fn normal_solo_retries_show_no_live_retry_and_no_storm() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    // A first 429 then recovery: healthy solo behaviour (streak 1).
    sidecar.append(&event_line(NOW - 3_000, 429, 1, 2_100, "req-a"));
    assert!(retry_for(&monitor.poll(NOW - 2_000)).is_none());
    sidecar.append(&event_line(NOW - 1_000, 200, 0, 0, "req-b"));
    assert!(retry_for(&monitor.poll(NOW)).is_none());
    let snapshot = monitor.snapshot(NOW);
    assert!(snapshot.storm.is_none());
    assert_eq!(snapshot.latest_request_id.as_deref(), Some("req-b"));
    assert_eq!((snapshot.throttled_in_window, snapshot.attempts_in_window), (1, 2));
}

#[test]
fn streak_of_two_or_more_shows_the_active_backoff_until_the_next_success() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    sidecar.append(&event_line(NOW - 6_000, 429, 1, 2_000, "r1"));
    sidecar.append(&event_line(NOW - 4_000, 429, 2, 4_100, "r2"));
    let retry = retry_for(&monitor.poll(NOW - 3_000)).expect("streak 2 is shown");
    assert_eq!(retry.label(), "Retrying Bedrock 429 (attempt 2, backoff 4.1s)");
    sidecar.append(&event_line(NOW - 1_000, 200, 0, 0, "r3"));
    assert!(retry_for(&monitor.poll(NOW)).is_none());
}

#[test]
fn an_abandoned_retry_stops_being_shown_after_its_backoff_and_grace() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    sidecar.append(&event_line(NOW, 429, 3, 8_000, "r1"));
    assert!(retry_for(&monitor.poll(NOW)).is_some());
    assert!(retry_for(&monitor.poll(NOW + 8_000 + RETRY_STALE_GRACE_MS)).is_some());
    assert!(retry_for(&monitor.poll(NOW + 8_000 + RETRY_STALE_GRACE_MS + 1)).is_none());
}

#[test]
fn exhausted_retries_do_not_claim_a_pending_retry() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    sidecar.append(&event_line(NOW, 429, 7, 0, "r1"));
    assert!(retry_for(&monitor.poll(NOW)).is_none());
}

#[test]
fn streak_of_five_raises_a_storm_and_it_clears_after_five_quiet_minutes() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    for streak in 1..=4 {
        sidecar.append(&event_line(
            NOW - 10_000 + i64::from(streak) * 1_000,
            429,
            streak,
            2_000,
            "r",
        ));
    }
    monitor.poll(NOW - 5_000);
    assert!(
        monitor.snapshot(NOW - 5_000).storm.is_none(),
        "streak 4 is below threshold"
    );
    sidecar.append(&event_line(NOW, 429, 5, 16_000, "req-storm"));
    monitor.poll(NOW);
    let storm = monitor.snapshot(NOW).storm.expect("streak 5 is a storm");
    assert_eq!(storm.reason, StormReason::Streak { streak: 5 });
    assert_eq!(storm.since_epoch_s, NOW / 1000);
    assert_eq!(monitor.snapshot(NOW).storm_episodes, 1);
    assert_eq!(monitor.snapshot(NOW).latest_request_id.as_deref(), Some("req-storm"));
    assert!(monitor.snapshot(NOW + STORM_QUIET_CLEAR_MS).storm.is_some());
    monitor.poll(NOW + STORM_QUIET_CLEAR_MS + 1);
    assert!(monitor.snapshot(NOW + STORM_QUIET_CLEAR_MS + 1).storm.is_none());
    // A later breach is a new episode.
    let later = NOW + STORM_QUIET_CLEAR_MS + 60_000;
    sidecar.append(&event_line(later, 429, 6, 20_000, "again"));
    monitor.poll(later);
    assert_eq!(monitor.snapshot(later).storm_episodes, 2);
    assert_eq!(monitor.snapshot(later).storm.unwrap().since_epoch_s, later / 1000);
}

#[test]
fn half_of_twelve_attempts_in_the_window_raises_a_storm_but_eleven_do_not() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    for n in 0..5 {
        sidecar.append(&event_line(NOW - 20_000 + n * 100, 429, 1, 2_000, "t"));
    }
    for n in 0..6 {
        sidecar.append(&event_line(NOW - 10_000 + n * 100, 200, 0, 0, "ok"));
    }
    monitor.poll(NOW);
    assert!(
        monitor.snapshot(NOW).storm.is_none(),
        "11 attempts is below the minimum"
    );
    sidecar.append(&event_line(NOW, 429, 1, 2_000, "t"));
    monitor.poll(NOW);
    let storm = monitor.snapshot(NOW).storm.expect("6/12 is 50%");
    assert_eq!(
        storm.reason,
        StormReason::Share {
            throttled: 6,
            attempts: 12
        }
    );
}

#[test]
fn a_healthy_solo_429_rate_never_storms() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    // ~14% 429s with streaks of 1-3, the measured healthy solo baseline.
    for n in 0..40 {
        let ts = NOW - 100_000 + n * 2_000;
        match n % 7 {
            0 => sidecar.append(&event_line(ts, 429, 1 + (n as u32 / 7) % 3, 2_000, "t")),
            _ => sidecar.append(&event_line(ts, 200, 0, 0, "ok")),
        }
    }
    monitor.poll(NOW);
    let snapshot = monitor.snapshot(NOW);
    assert!(snapshot.storm.is_none());
    assert!(snapshot.throttled_share() < 0.2);
    assert_eq!(snapshot.max_streak_in_window, 3);
}

#[test]
fn old_records_age_out_of_the_window_and_do_not_resurrect_a_storm() {
    let sidecar = Sidecar::new();
    // A storm that ended long before the engine started tailing.
    sidecar.append(&event_line(NOW - 3_600_000, 429, 9, 20_000, "old"));
    let monitor = monitor_for(&sidecar);
    monitor.poll(NOW);
    let snapshot = monitor.snapshot(NOW);
    assert!(snapshot.storm.is_none());
    assert_eq!(snapshot.attempts_in_window, 0);
}

#[test]
fn partial_lines_garbage_and_truncation_are_tolerated() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    let full = event_line(NOW - 1_000, 429, 2, 4_000, "r");
    let (head, tail) = full.split_at(20);
    sidecar.append("not json\n");
    sidecar.append(head);
    assert!(retry_for(&monitor.poll(NOW)).is_none(), "partial line is held back");
    sidecar.append(tail);
    assert!(retry_for(&monitor.poll(NOW)).is_some());
    // Replace the file with a shorter one: tail restarts from the top.
    std::fs::write(&sidecar.path, event_line(NOW, 200, 0, 0, "fresh")).unwrap();
    assert!(retry_for(&monitor.poll(NOW)).is_none());
    assert_eq!(monitor.snapshot(NOW).latest_request_id.as_deref(), Some("fresh"));
}

#[test]
fn rolling_metrics_span_runs_and_active_time_accrues_only_while_runs_are_live() {
    let a = Sidecar::new();
    let b = Sidecar::new();
    let monitor = BedrockThrottleMonitor::new();
    monitor.poll(NOW);
    monitor.sync_runs(&[("a".to_owned(), a.path.clone()), ("b".to_owned(), b.path.clone())]);
    a.append(&event_line(NOW + 1_000, 429, 1, 2_000, "a1"));
    b.append(&event_line(NOW + 1_500, 200, 0, 0, "b1"));
    monitor.poll(NOW + 10_000);
    monitor.poll(NOW + 20_000);
    let snapshot = monitor.snapshot(NOW + 20_000);
    assert_eq!(snapshot.occupancy, 2);
    assert_eq!((snapshot.throttled_in_window, snapshot.attempts_in_window), (1, 2));
    assert_eq!(snapshot.active_secs, 20);
    monitor.sync_runs(&[]);
    monitor.poll(NOW + 200_000);
    assert_eq!(monitor.snapshot(NOW + 200_000).active_secs, 20);
    monitor.reset();
    assert_eq!(monitor.snapshot(NOW).storm_episodes, 0);
}
