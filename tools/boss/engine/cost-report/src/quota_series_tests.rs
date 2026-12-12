use super::*;
use boss_protocol::{CostMeasurement, DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaHistoryInterval};
use boss_usage_report::RunFold;

fn interval(start: i64, end: i64, change: f64) -> DriverQuotaHistoryInterval {
    DriverQuotaHistoryInterval::builder()
        .driver("claude")
        .start_epoch_s(start)
        .end_epoch_s(end)
        .start_used_percent(10.0)
        .end_used_percent(10.0 + change)
        .window(DriverQuotaWindow::Weekly)
        .tokens(
            CostMeasurement::builder()
                .input_tokens(100)
                .output_tokens(20)
                .cache_read_tokens(300)
                .runs_total(1)
                .runs_measured(1)
                .runs_unmeasured(0)
                .runs_zero(0)
                .total_tokens(420)
                .estimated_usd_partial(false)
                .build(),
        )
        .build()
}

fn idle_interval(start: i64, end: i64, change: f64) -> DriverQuotaHistoryInterval {
    DriverQuotaHistoryInterval::builder()
        .driver("claude")
        .start_epoch_s(start)
        .end_epoch_s(end)
        .start_used_percent(10.0)
        .end_used_percent(10.0 + change)
        .window(DriverQuotaWindow::Weekly)
        .tokens(RunFold::default().finish())
        .build()
}

fn buckets(intervals: Vec<DriverQuotaHistoryInterval>) -> Vec<DriverQuotaUsageBucket> {
    build_quota_usage_buckets(
        &DriverQuotaHistory {
            intervals,
            samples: vec![],
        },
        UsageBucketWidth::Hour,
        1800,
    )
}

fn day_buckets(intervals: Vec<DriverQuotaHistoryInterval>) -> Vec<DriverQuotaUsageBucket> {
    build_quota_usage_buckets(
        &DriverQuotaHistory {
            intervals,
            samples: vec![],
        },
        UsageBucketWidth::Day,
        1800,
    )
}

#[test]
fn sums_engine_values_and_keeps_missing_classes_unknown() {
    let result = buckets(vec![interval(100, 1000, 2.0), interval(1000, 1900, 3.0)]);
    assert_eq!(result[0].used_percent_change, Some(5.0));
    assert_eq!(result[0].input_tokens, Some(200));
    assert_eq!(result[0].cache_creation_tokens, None);
    assert_eq!(result[0].observed_seconds, 1800);
}

#[test]
fn whole_pairs_follow_the_endpoint_bucket_without_prorating() {
    let result = buckets(vec![interval(3500, 4400, 2.0)]);
    assert_eq!(result[0].start_epoch_s, 3600);
    assert_eq!(result[0].used_percent_change, Some(2.0));
    assert_eq!(result[0].input_tokens, Some(100));
    assert!(!result[0].has_gap);
}

#[test]
fn resets_suppress_delta_but_keep_tokens_and_zero_is_measured() {
    let mut reset = interval(100, 1000, -9.0);
    reset.crossed_reset = true;
    let result = buckets(vec![reset]);
    assert!(result[0].crossed_reset);
    assert_eq!(result[0].used_percent_change, None);
    assert_eq!(result[0].input_tokens, Some(100));
    assert_eq!(
        buckets(vec![interval(100, 1000, 0.0)])[0].used_percent_change,
        Some(0.0)
    );
}

#[test]
fn missed_samples_and_failed_probes_are_gaps_not_interpolated() {
    let result = buckets(vec![interval(100, 2800, 8.0)]);
    assert!(result[0].has_gap);
    assert_eq!(result[0].used_percent_change, None);
    assert_eq!(result[0].input_tokens, None);
    let history = DriverQuotaHistory {
        intervals: vec![interval(100, 1000, 2.0)],
        samples: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: 500,
            outcome: DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Timeout,
                reason: "timeout".into(),
            },
        }],
    };
    assert!(build_quota_usage_buckets(&history, UsageBucketWidth::Hour, 1800)[0].has_gap);
}

#[test]
fn separate_allowances_and_drivers_never_merge() {
    let weekly = interval(100, 1000, 1.0);
    let mut session = weekly.clone();
    session.limit_id = Some("session".into());
    session.window = DriverQuotaWindow::Other { minutes: 300 };
    let mut codex = weekly.clone();
    codex.driver = "codex".into();
    let result = buckets(vec![weekly, session, codex]);
    assert!(
        result
            .iter()
            .all(|b| b.used_percent_change == Some(1.0) && b.input_tokens == Some(100))
    );
    assert!(result.iter().any(|b| b.driver == "codex"));
    assert!(result.iter().any(|b| b.limit_id.as_deref() == Some("session")));
}

#[test]
fn unknown_tokens_do_not_erase_provider_readings() {
    let mut unknown = interval(1000, 1900, 1.0);
    unknown.tokens_unknown = true;
    let result = buckets(vec![interval(100, 1000, 2.0), unknown]);
    assert_eq!(result[0].used_percent_change, Some(3.0));
    assert_eq!(result[0].input_tokens, None);
}

#[test]
fn trailing_failure_has_a_visible_gap_without_a_later_reading() {
    let history = DriverQuotaHistory {
        intervals: vec![interval(100, 1000, 2.0)],
        samples: vec![DriverQuotaEntry {
            driver: "claude".into(),
            observed_at_epoch_s: 4000,
            outcome: DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Timeout,
                reason: "timeout".into(),
            },
        }],
    };
    let result = build_quota_usage_buckets(&history, UsageBucketWidth::Hour, 1800);
    let measured = result.iter().find(|b| b.start_epoch_s == 0).unwrap();
    assert_eq!(measured.used_percent_change, Some(2.0));
    let missing = result.iter().find(|b| b.start_epoch_s == 3600).unwrap();
    assert!(missing.has_gap);
    assert_eq!(missing.used_percent_change, None);
    assert_eq!(missing.input_tokens, None);
    assert_eq!(missing.observed_seconds, 0);
}

#[test]
fn idle_intervals_contribute_measured_zero_without_erasing_other_classes() {
    let idle = idle_interval(100, 1000, 0.0);
    assert_eq!(idle.tokens.runs_total, 0);
    assert!(idle.tokens.input_tokens.is_none());
    let mixed = buckets(vec![idle.clone(), interval(1000, 1900, 3.0)]);
    assert_eq!(mixed[0].used_percent_change, Some(3.0));
    assert_eq!(mixed[0].input_tokens, Some(100));
    assert_eq!(mixed[0].output_tokens, Some(20));
    let all_idle = buckets(vec![idle, idle_interval(1000, 1900, 1.0)]);
    assert_eq!(all_idle[0].used_percent_change, Some(1.0));
    assert_eq!(all_idle[0].input_tokens, Some(0));
    assert_eq!(all_idle[0].output_tokens, Some(0));
    assert_eq!(all_idle[0].cache_creation_tokens, Some(0));
    assert_eq!(all_idle[0].cache_read_tokens, Some(0));
}

#[test]
fn idle_zero_does_not_override_an_unknown_class() {
    let mut unknown = interval(100, 1000, 2.0);
    unknown.tokens_unknown = true;
    let result = buckets(vec![unknown, idle_interval(1000, 1900, 1.0)]);
    assert_eq!(result[0].used_percent_change, Some(3.0));
    assert_eq!(result[0].input_tokens, None);
}

#[test]
fn day_buckets_keep_clean_sums_when_a_reset_or_gap_is_also_present() {
    let mut reset = interval(1000, 1900, -9.0);
    reset.crossed_reset = true;
    let gap = interval(1900, 4000, 8.0);
    let result = day_buckets(vec![interval(100, 1000, 2.0), reset, gap]);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].start_epoch_s, 0);
    assert!(result[0].crossed_reset);
    assert!(result[0].has_gap);
    assert_eq!(result[0].used_percent_change, Some(2.0));
    assert_eq!(result[0].input_tokens, Some(200));
    assert_eq!(result[0].observed_seconds, 1800);
}

#[test]
fn a_day_bucket_with_only_gaps_or_resets_stays_unknown() {
    let mut reset = interval(100, 1000, -9.0);
    reset.crossed_reset = true;
    let gap = interval(1900, 4000, 8.0);
    let only_reset = day_buckets(vec![reset.clone()]);
    assert!(only_reset[0].crossed_reset);
    assert_eq!(only_reset[0].used_percent_change, None);
    assert_eq!(only_reset[0].input_tokens, Some(100));
    let only_gap = day_buckets(vec![gap]);
    assert!(only_gap[0].has_gap);
    assert_eq!(only_gap[0].used_percent_change, None);
    assert_eq!(only_gap[0].input_tokens, None);
    assert_eq!(only_gap[0].observed_seconds, 0);
}

#[test]
fn missing_class_invalidates_only_that_class_across_the_bucket() {
    let measured = interval(100, 1000, 2.0);
    let mut partial = interval(1000, 1900, 3.0);
    partial.tokens.input_tokens = None;
    partial.tokens.tokens_partial = true;
    let result = buckets(vec![measured, partial]);
    assert_eq!(result[0].used_percent_change, Some(5.0));
    assert_eq!(result[0].input_tokens, None);
    assert_eq!(result[0].output_tokens, Some(40));
    assert_eq!(result[0].cache_read_tokens, Some(600));
}
