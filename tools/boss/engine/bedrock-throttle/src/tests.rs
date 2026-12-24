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
        let path = dir.path().join("throttle-events.jsonl");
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
    assert!(retry_for(&monitor.poll(NOW - 2_000, |_| true)).is_none());
    sidecar.append(&event_line(NOW - 1_000, 200, 0, 0, "req-b"));
    assert!(retry_for(&monitor.poll(NOW, |_| true)).is_none());
    let snapshot = monitor.snapshot(NOW);
    assert!(snapshot.storm.is_none());
    assert_eq!(snapshot.latest_request_id.as_deref(), Some("req-a"));
    assert_eq!((snapshot.throttled_in_window, snapshot.attempts_in_window), (1, 2));
}

#[test]
fn streak_of_two_or_more_shows_the_active_backoff_until_the_next_success() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    sidecar.append(&event_line(NOW - 6_000, 429, 1, 2_000, "r1"));
    sidecar.append(&event_line(NOW - 4_000, 429, 2, 4_100, "r2"));
    let retry = retry_for(&monitor.poll(NOW - 3_000, |_| true)).expect("streak 2 is shown");
    assert_eq!(retry.label(), "Retrying Bedrock 429 (attempt 2, backoff 4.1s)");
    sidecar.append(&event_line(NOW - 1_000, 200, 0, 0, "r3"));
    assert!(retry_for(&monitor.poll(NOW, |_| true)).is_none());
}

#[test]
fn an_abandoned_retry_stops_being_shown_after_its_backoff_and_grace() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    sidecar.append(&event_line(NOW, 429, 3, 8_000, "r1"));
    assert!(retry_for(&monitor.poll(NOW, |_| true)).is_some());
    assert!(retry_for(&monitor.poll(NOW + 8_000 + RETRY_STALE_GRACE_MS, |_| true)).is_some());
    assert!(retry_for(&monitor.poll(NOW + 8_000 + RETRY_STALE_GRACE_MS + 1, |_| true)).is_none());
}

#[test]
fn exhausted_retries_do_not_claim_a_pending_retry() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    sidecar.append(&event_line(NOW, 429, 7, 0, "r1"));
    assert!(retry_for(&monitor.poll(NOW, |_| true)).is_none());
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
    monitor.poll(NOW - 5_000, |_| true);
    assert!(
        monitor.snapshot(NOW - 5_000).storm.is_none(),
        "streak 4 is below threshold"
    );
    sidecar.append(&event_line(NOW, 429, 5, 16_000, "req-storm"));
    monitor.poll(NOW, |_| true);
    let storm = monitor.snapshot(NOW).storm.expect("streak 5 is a storm");
    assert_eq!(storm.reason, StormReason::Streak { streak: 5 });
    assert_eq!(storm.since_epoch_s, NOW / 1000);
    assert_eq!(monitor.snapshot(NOW).storm_episodes, 1);
    assert_eq!(monitor.snapshot(NOW).latest_request_id.as_deref(), Some("req-storm"));
    assert!(monitor.snapshot(NOW + STORM_QUIET_CLEAR_MS).storm.is_some());
    monitor.poll(NOW + STORM_QUIET_CLEAR_MS + 1, |_| true);
    assert!(monitor.snapshot(NOW + STORM_QUIET_CLEAR_MS + 1).storm.is_none());
    // A later breach is a new episode.
    let later = NOW + STORM_QUIET_CLEAR_MS + 60_000;
    sidecar.append(&event_line(later, 429, 6, 20_000, "again"));
    monitor.poll(later, |_| true);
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
    monitor.poll(NOW, |_| true);
    assert!(
        monitor.snapshot(NOW).storm.is_none(),
        "11 attempts is below the minimum"
    );
    sidecar.append(&event_line(NOW, 429, 1, 2_000, "t"));
    monitor.poll(NOW, |_| true);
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
    monitor.poll(NOW, |_| true);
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
    monitor.poll(NOW, |_| true);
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
    assert!(
        retry_for(&monitor.poll(NOW, |_| true)).is_none(),
        "partial line is held back"
    );
    sidecar.append(tail);
    assert!(retry_for(&monitor.poll(NOW, |_| true)).is_some());
    // Replace the file with a shorter one: tail restarts from the top.
    std::fs::write(&sidecar.path, event_line(NOW, 200, 0, 0, "fresh")).unwrap();
    assert!(retry_for(&monitor.poll(NOW, |_| true)).is_none());
    assert_eq!(monitor.snapshot(NOW).latest_request_id.as_deref(), Some("r"));
}

#[test]
fn rolling_metrics_span_runs() {
    let a = Sidecar::new();
    let b = Sidecar::new();
    let monitor = BedrockThrottleMonitor::new();
    monitor.sync_runs(&[("a".to_owned(), a.path.clone()), ("b".to_owned(), b.path.clone())]);
    a.append(&event_line(NOW + 1_000, 429, 1, 2_000, "a1"));
    b.append(&event_line(NOW + 1_500, 200, 0, 0, "b1"));
    monitor.poll(NOW + 10_000, |_| true);
    let snapshot = monitor.snapshot(NOW + 10_000);
    assert_eq!(snapshot.occupancy, 2);
    assert_eq!((snapshot.throttled_in_window, snapshot.attempts_in_window), (1, 2));
    monitor.reset(NOW + 10_000);
    assert_eq!(monitor.snapshot(NOW).occupancy, 0);
}

#[test]
fn active_time_accrues_only_while_a_turn_is_in_flight() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    let active = |at: i64, executing: bool| {
        monitor.poll(NOW + at, |_| executing);
        monitor.snapshot(NOW + at).active_secs
    };
    // Idle, then executing, then idle again, with the run tailed throughout.
    assert_eq!(active(0, false), 0);
    assert_eq!(active(10_000, false), 0);
    assert_eq!(active(20_000, true), 0);
    assert_eq!(active(30_000, true), 10);
    assert_eq!(active(40_000, true), 20);
    assert_eq!(active(50_000, false), 20);
    assert_eq!(active(60_000, false), 20);
    sidecar.append(&event_line(NOW + 61_000, 200, 0, 0, "idle"));
    assert_eq!(active(62_000, false), 20);
    assert_eq!(monitor.snapshot(NOW + 62_000).latest_request_id.as_deref(), None);
}

#[test]
fn another_requests_response_does_not_hide_a_pending_backoff() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    let row = |ts: i64, call: &str, status: u16, streak: u32, backoff: u64| {
        sidecar.append(&format!(
            "{{\"ts_ms\":{ts},\"call_id\":\"{call}\",\"status\":{status},\"streak\":{streak},\"backoff_ms\":{backoff}}}\n"
        ));
        retry_for(&monitor.poll(ts, |_| true)).map(|retry| retry.streak)
    };
    assert_eq!(row(NOW, "a", 429, 3, 8_000), Some(3));
    assert_eq!(row(NOW + 100, "b", 429, 1, 2_000), Some(3));
    assert_eq!(row(NOW + 200, "b", 200, 0, 0), Some(3));
    assert_eq!(row(NOW + 300, "b", 429, 4, 9_000), Some(4));
    assert_eq!(row(NOW + 400, "a", 200, 0, 0), Some(4));
    assert_eq!(row(NOW + 500, "b", 200, 0, 0), None);
}

#[test]
fn rows_written_just_before_a_run_vanishes_are_counted_once() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    monitor.poll(NOW, |_| true);
    sidecar.append(&event_line(NOW, 429, 2, 4_000, "last"));
    monitor.sync_runs(&[]);
    assert!(monitor.poll(NOW, |_| false).is_empty());
    monitor.sync_runs(&[]);
    monitor.poll(NOW, |_| false);
    let snapshot = monitor.snapshot(NOW);
    assert_eq!((snapshot.throttled_in_window, snapshot.attempts_in_window), (1, 1));
    assert_eq!(snapshot.occupancy, 0);
}

#[test]
fn a_replaced_sidecar_of_equal_or_larger_size_is_reread_from_the_start() {
    let sidecar = Sidecar::new();
    let monitor = monitor_for(&sidecar);
    let latest = |text: String| {
        std::fs::write(&sidecar.path, text).unwrap();
        monitor.poll(NOW, |_| true);
        monitor.snapshot(NOW)
    };
    latest(event_line(NOW, 429, 1, 0, "aaa"));
    let equal = latest(event_line(NOW, 429, 1, 0, "bbb"));
    assert_eq!(equal.latest_request_id.as_deref(), Some("bbb"));
    assert_eq!(equal.attempts_in_window, 2);
    let larger = latest(event_line(NOW, 429, 1, 0, "cccc") + &event_line(NOW, 429, 1, 0, "dddd"));
    assert_eq!(larger.latest_request_id.as_deref(), Some("dddd"));
    assert_eq!(larger.attempts_in_window, 4);
}

#[cfg(unix)]
#[test]
fn a_symlinked_sidecar_is_not_followed() {
    let target = Sidecar::new();
    target.append(&event_line(NOW, 200, 0, 0, "elsewhere"));
    let sidecar = Sidecar::new();
    std::os::unix::fs::symlink(&target.path, &sidecar.path).unwrap();
    let monitor = monitor_for(&sidecar);
    monitor.poll(NOW, |_| true);
    assert_eq!(monitor.snapshot(NOW).attempts_in_window, 0);
}

#[test]
fn latest_throttled_request_is_selected_by_timestamp_across_runs() {
    let a = Sidecar::new();
    let b = Sidecar::new();
    let monitor = BedrockThrottleMonitor::new();
    monitor.sync_runs(&[("a".into(), a.path.clone()), ("b".into(), b.path.clone())]);
    a.append(&event_line(NOW + 20, 429, 5, 2000, "newest-throttle"));
    a.append(&event_line(NOW + 30, 200, 0, 0, "success"));
    b.append(&event_line(NOW + 10, 429, 5, 2000, "older-throttle"));
    monitor.poll(NOW + 40, |_| true);
    assert_eq!(
        monitor.snapshot(NOW + 40).latest_request_id.as_deref(),
        Some("newest-throttle")
    );
    // An older row arriving in a later poll must not replace the evidence.
    b.append(&event_line(NOW + 15, 429, 5, 2000, "late-arrival"));
    monitor.poll(NOW + 50, |_| true);
    assert_eq!(
        monitor.snapshot(NOW + 50).latest_request_id.as_deref(),
        Some("newest-throttle")
    );
}

#[test]
fn idle_run_loses_retry_even_while_another_run_remains_busy() {
    let a = Sidecar::new();
    let b = Sidecar::new();
    let monitor = BedrockThrottleMonitor::new();
    monitor.sync_runs(&[("a".into(), a.path.clone()), ("b".into(), b.path.clone())]);
    a.append(&event_line(NOW, 429, 3, 8000, "a"));
    b.append(&event_line(NOW, 429, 3, 8000, "b"));
    assert!(monitor.poll(NOW, |_| true).iter().all(|(_, retry)| retry.is_some()));
    let retries = monitor.poll(NOW + 1, |id| id == "b");
    assert!(retries[0].1.is_none());
    assert!(retries[1].1.is_some());
    assert!(monitor.poll(NOW + 2, |_| true)[0].1.is_none());
    assert_eq!(monitor.snapshot(NOW + 2).throttled_in_window, 2);
}

#[cfg(unix)]
#[test]
fn symlinked_sidecar_parent_reports_error_once_and_fires_zero_progress_once_per_run() {
    let dir = tempfile::tempdir().unwrap();
    let durable = dir.path().join("durable");
    std::fs::create_dir(&durable).unwrap();
    let alias = dir.path().join("sessions");
    std::os::unix::fs::symlink(&durable, &alias).unwrap();
    let broken_path = alias.join("throttle-events.jsonl");

    let monitor = BedrockThrottleMonitor::new();
    monitor.resume_from(None);
    monitor.sync_runs(&[("run-symlink".to_owned(), broken_path.clone())]);

    std::fs::write(&broken_path, event_line(NOW, 200, 0, 0, "r1")).unwrap();
    let first = monitor.poll_for_concurrency(NOW, |_| true);
    assert_eq!(first.sidecar_errors.len(), 1);
    assert!(
        first.sidecar_errors[0].error.contains("not a real directory"),
        "{:?}",
        first.sidecar_errors
    );
    assert!(!monitor.has_pending_zero_progress_check(NOW));

    // Repeated polls with the same containment error do not spam `sidecar_errors`.
    let second = monitor.poll_for_concurrency(NOW + 10_000, |_| true);
    assert!(second.sidecar_errors.is_empty());

    // After several minutes of executing after the sidecar appeared, zero progress
    // is reported once and never repeated on later polls of the same run.
    for step in (20_000..=ZERO_PROGRESS_WARN_AFTER_MS).step_by(20_000) {
        monitor.poll_for_concurrency(NOW + step, |_| true);
    }
    assert!(monitor.has_pending_zero_progress_check(NOW + ZERO_PROGRESS_WARN_AFTER_MS));
    let diagnostics = monitor.take_zero_progress_diagnostics(NOW + ZERO_PROGRESS_WARN_AFTER_MS, true, 1, 1);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].run_id, "run-symlink");
    assert!(
        diagnostics[0].reason.contains("throttle sidecar could not be read"),
        "{diagnostics:?}"
    );
    assert!(!monitor.has_pending_zero_progress_check(NOW + ZERO_PROGRESS_WARN_AFTER_MS + 30_000));
    assert!(
        monitor
            .take_zero_progress_diagnostics(NOW + ZERO_PROGRESS_WARN_AFTER_MS + 30_000, true, 1, 1)
            .is_empty()
    );
}

#[test]
fn recorded_progress_suppresses_zero_progress_diagnostic_and_discards_are_reported() {
    let sidecar = Sidecar::new();
    let monitor = BedrockThrottleMonitor::new();
    monitor.resume_from(None);
    monitor.sync_runs(&[("run-ok".to_owned(), sidecar.path.clone())]);

    monitor.poll_for_concurrency(NOW, |_| true);
    sidecar.append(&event_line(NOW + 10_000, 200, 0, 0, "ok-1"));
    monitor.poll_for_concurrency(NOW + 10_000, |_| true);
    let flushed = monitor.poll_for_concurrency(NOW + 30_000, |_| true);
    assert!(flushed.concurrency_sample.is_some());
    assert_eq!(flushed.sample_runs, vec!["run-ok".to_owned()]);
    monitor.note_progress_recorded(&flushed.sample_runs);

    for step in (40_000..=ZERO_PROGRESS_WARN_AFTER_MS + 60_000).step_by(20_000) {
        monitor.poll_for_concurrency(NOW + step, |_| true);
    }
    assert!(!monitor.has_pending_zero_progress_check(NOW + ZERO_PROGRESS_WARN_AFTER_MS + 60_000));

    // Ending the run with unconfirmed active time reports the discarded duration.
    let ended = monitor.poll_for_concurrency(NOW + ZERO_PROGRESS_WARN_AFTER_MS + 70_000, |_| false);
    assert_eq!(ended.discarded_progress.len(), 1);
    assert!(
        ended.discarded_progress[0]
            .reason
            .contains("executing runs changed before a next request confirmed active time")
    );
    assert!(ended.discarded_progress[0].active_ms > 0);
}
