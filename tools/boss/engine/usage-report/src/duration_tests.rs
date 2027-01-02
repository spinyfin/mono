//! Duration aggregation: denominators, censoring, launch-driver attribution.

use boss_protocol::{
    DriverSource, DurationMetric, DurationSampleUnit, DurationWindowBasis, UsageDimension, UsageFilter,
};

use super::*;
use crate::duration::{
    CAVEAT_DRIVER_INFERRED, CAVEAT_DRIVER_INFERRED_EXCLUDED, duration_unavailable_reason, note, quantiles,
};

const SINCE: i64 = 1_000;
const UNTIL: i64 = 2_000;
const AS_OF: i64 = 3_000;

fn query() -> UsageRowsQuery {
    UsageRowsQuery::builder()
        .since_epoch_s(SINCE)
        .until_epoch_s(UNTIL)
        .generated_at_epoch_s(AS_OF)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build()
}

fn exec(
    id: &str,
    kind: &str,
    status: &str,
    started: Option<i64>,
    finished: Option<i64>,
    driver: RecordedDriver,
) -> UsageDurationExecutionRecord {
    UsageDurationExecutionRecord::builder()
        .execution_id(id)
        .work_item_id("t1")
        .execution_kind(kind)
        .execution_status(status)
        .execution_created_at_epoch_s(started.unwrap_or(SINCE))
        .maybe_execution_started_at_epoch_s(started)
        .maybe_execution_finished_at_epoch_s(finished)
        .driver(driver)
        .build()
}

fn run(execution_id: &str, run_id: &str, active: Option<i64>) -> UsageDurationRunRecord {
    UsageDurationRunRecord::builder()
        .execution_id(execution_id)
        .run_id(run_id)
        .maybe_agent_active_ms(active)
        .maybe_active_time_complete(active.map(|_| true))
        .build()
}

fn run_with_completeness(
    execution_id: &str,
    run_id: &str,
    active: Option<i64>,
    complete: Option<bool>,
) -> UsageDurationRunRecord {
    UsageDurationRunRecord::builder()
        .execution_id(execution_id)
        .run_id(run_id)
        .maybe_agent_active_ms(active)
        .maybe_active_time_complete(complete)
        .build()
}

fn records(
    executions: Vec<UsageDurationExecutionRecord>,
    duration_runs: Vec<UsageDurationRunRecord>,
) -> UsageWindowRecords {
    UsageWindowRecords {
        duration_executions: executions,
        duration_runs,
        tasks: vec![
            UsageTaskRecord::builder()
                .task_id("t1")
                .name("task t1")
                .kind("task")
                .status("done")
                .product_id("prod")
                .chain_root_id("t1")
                .run_count_all_time(0)
                .build(),
        ],
        ..Default::default()
    }
}

fn launch(slug: &str) -> RecordedDriver {
    RecordedDriver::LaunchTuple(slug.to_owned())
}

fn report_of(
    executions: Vec<UsageDurationExecutionRecord>,
    duration_runs: Vec<UsageDurationRunRecord>,
) -> boss_protocol::ExecutionDurationReport {
    build_execution_duration_report(&query(), &records(executions, duration_runs))
}

#[test]
fn quantiles_match_the_documented_median_and_p90_rules() {
    let mut empty: [i64; 0] = [];
    assert_eq!(quantiles(&mut empty), (None, None, None, None));

    let mut one = [10];
    assert_eq!(quantiles(&mut one), (Some(10.0), Some(10.0), Some(10.0), Some(10)));

    let mut pair = [10, 30];
    assert_eq!(quantiles(&mut pair), (Some(20.0), Some(20.0), Some(30.0), Some(40)));

    let mut ten: Vec<i64> = (1..=10).collect();
    let (_, median, p90, sum) = quantiles(&mut ten);
    assert_eq!(median, Some(5.5));
    assert_eq!(p90, Some(9.0), "nearest-rank ceil(0.9*10)=9");
    assert_eq!(sum, Some(55));
}

#[test]
fn no_samples_are_null_quantiles_not_zero() {
    let report = report_of(Vec::new(), Vec::new());
    assert_eq!(report.sample_unit, DurationSampleUnit::Execution);
    assert_eq!(report.window_basis, DurationWindowBasis::ExecutionFirstStart);
    assert_eq!(report.wall.metric, DurationMetric::RawWall);
    assert_eq!(report.complete_active.metric, DurationMetric::CompleteActive);
    assert!(report.wall.median_ms.is_none());
    assert!(report.wall.mean_ms.is_none());
    assert!(report.wall.p90_ms.is_none());
    assert!(report.wall.sum_ms.is_none());
    assert_eq!(report.wall.coverage.eligible, 0);
    assert_eq!(report.wall.coverage.measured, 0);
    let corrected = report.wall_excl_sleep.as_ref().expect("corrected coverage");
    assert_eq!(corrected.coverage.eligible, 0);
    assert!(corrected.median_ms.is_none());
    assert_eq!(report.notes[0].code, note::SLEEP_CORRECTION_UNAVAILABLE);
}

#[test]
fn corrected_quantiles_only_include_measured_samples_and_preserve_diagnostics() {
    use boss_protocol::{DurationCorrection, ExecutionDurationTiming, TimingQuality};
    let mut executions = Vec::new();
    for (id, quality, point) in [
        ("zero", TimingQuality::Measured, Some(0)),
        ("measured", TimingQuality::Measured, Some(40_000)),
        ("partial", TimingQuality::Partial, None),
        ("old", TimingQuality::BeforeCoverage, None),
        ("remote", TimingQuality::Missing, None),
        ("jump", TimingQuality::Discontinuity, None),
        ("capped", TimingQuality::QueryLimit, None),
    ] {
        let mut execution = exec(
            id,
            "task_implementation",
            "completed",
            Some(SINCE),
            Some(SINCE + 100),
            launch("claude"),
        );
        execution.timing = Some(
            ExecutionDurationTiming::builder()
                .host_id("local")
                .coverage_start_epoch_s(SINCE)
                .covered_ms(100_000)
                .uncovered_ms(0)
                .resolution_ms(1000)
                .wall_excl_sleep(DurationCorrection {
                    quality,
                    point_ms: point,
                    lower_bound_ms: Some(point.unwrap_or(0)),
                    upper_bound_ms: Some(point.unwrap_or(100_000)),
                })
                .wall_excl_sleep_and_engine_down(DurationCorrection {
                    quality: TimingQuality::UncertainExit,
                    point_ms: None,
                    lower_bound_ms: Some(0),
                    upper_bound_ms: Some(100_000),
                })
                .build(),
        );
        executions.push(execution);
    }
    executions.push(exec(
        "running",
        "task_implementation",
        "running",
        Some(SINCE),
        None,
        launch("claude"),
    ));
    executions.push(exec(
        "never",
        "task_implementation",
        "failed",
        None,
        None,
        launch("claude"),
    ));
    let mut records = records(executions, vec![]);
    records.host_timing_since_epoch_s = Some(SINCE);
    let report = build_execution_duration_report(&query(), &records);
    let corrected = report.wall_excl_sleep.as_ref().unwrap();
    assert_eq!(corrected.median_ms, Some(20_000.0));
    assert_eq!(corrected.p90_ms, Some(40_000.0));
    assert_eq!(corrected.mean_ms, Some(20_000.0));
    assert_eq!(corrected.coverage.eligible, 7);
    assert_eq!(corrected.coverage.measured, 2);
    assert_eq!(corrected.coverage.partial, 2);
    assert_eq!(corrected.coverage.missing, 2);
    assert_eq!(corrected.coverage.invalid, 1);
    assert_eq!(corrected.coverage.censored, 1);
    assert_eq!(corrected.coverage.never_started, 1);
    assert_eq!(report.groups[0].wall_excl_sleep.as_ref(), Some(corrected));
    assert_eq!(
        report
            .wall_excl_sleep_and_engine_down
            .as_ref()
            .unwrap()
            .coverage
            .partial,
        7
    );
    assert!(
        report
            .wall_excl_sleep_and_engine_down
            .as_ref()
            .unwrap()
            .median_ms
            .is_none()
    );
    assert_eq!(report.timing.len(), 7);
    assert_eq!(report.host_timing_since_epoch_s, Some(SINCE));
    assert!(
        !report
            .notes
            .iter()
            .any(|n| n.code == note::SLEEP_CORRECTION_UNAVAILABLE)
    );
}

#[test]
fn terminal_started_execution_is_one_wall_sample() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_160),
            launch("claude"),
        )],
        vec![run("e1", "r1", Some(5_000))],
    );
    assert_eq!(report.wall.coverage.eligible, 1);
    assert_eq!(report.wall.coverage.measured, 1);
    assert_eq!(report.wall.median_ms, Some(60_000.0));
    assert_eq!(report.wall.sum_ms, Some(60_000));
    assert_eq!(report.complete_active.median_ms, Some(5_000.0));
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].driver, "claude");
    assert_eq!(report.groups[0].driver_source, DriverSource::LaunchTuple);
    assert_eq!(report.groups[0].execution_kind, "task_implementation");
    assert_eq!(report.groups[0].pipeline_stage, "filed_work");
}

#[test]
fn no_token_run_still_yields_wall_time() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "failed",
            Some(1_100),
            Some(1_130),
            launch("codex"),
        )],
        Vec::new(),
    );
    assert_eq!(report.wall.coverage.measured, 1);
    assert_eq!(report.wall.median_ms, Some(30_000.0));
    assert_eq!(report.complete_active.coverage.eligible, 1);
    assert_eq!(report.complete_active.coverage.missing, 1);
    assert!(report.complete_active.median_ms.is_none());
}

#[test]
fn multi_run_execution_is_one_wall_sample_and_sums_complete_active() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_400),
            launch("claude"),
        )],
        vec![run("e1", "r1", Some(1_000)), run("e1", "r2", Some(2_000))],
    );
    assert_eq!(report.wall.coverage.measured, 1);
    assert_eq!(report.wall.median_ms, Some(300_000.0));
    assert_eq!(report.complete_active.coverage.measured, 1);
    assert_eq!(report.complete_active.median_ms, Some(3_000.0));
}

#[test]
fn duplicate_run_ids_count_once() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("claude"),
        )],
        vec![run("e1", "r1", Some(1_000)), run("e1", "r1", Some(1_000))],
    );
    assert_eq!(report.complete_active.median_ms, Some(1_000.0));
}

#[test]
fn resumed_execution_uses_first_start_through_final_finish() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_800),
            launch("claude"),
        )],
        vec![run("e1", "r_first", Some(100)), run("e1", "r_resume", Some(250))],
    );
    assert_eq!(report.wall.median_ms, Some(700_000.0));
    assert_eq!(report.complete_active.median_ms, Some(350.0));
}

#[test]
fn unfinished_execution_is_censored_and_excluded_from_completed_quantiles() {
    let report = report_of(
        vec![
            exec(
                "done",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_200),
                launch("claude"),
            ),
            exec(
                "live",
                "task_implementation",
                "running",
                Some(1_500),
                None,
                launch("claude"),
            ),
        ],
        vec![run("done", "r1", Some(10)), run("live", "r2", Some(99))],
    );
    assert_eq!(report.wall.coverage.eligible, 1);
    assert_eq!(report.wall.coverage.measured, 1);
    assert_eq!(report.wall.coverage.censored, 1);
    assert_eq!(report.wall.median_ms, Some(100_000.0));
    assert_eq!(report.censored_age.coverage.measured, 1);
    assert_eq!(report.censored_age.median_ms, Some(1_500_000.0));
    assert!(
        report.complete_active.median_ms == Some(10.0),
        "live run active time is not a complete-active sample"
    );
}

#[test]
fn never_started_sits_outside_the_eligible_denominator() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "failed",
            None,
            None,
            launch("claude"),
        )],
        Vec::new(),
    );
    assert_eq!(report.wall.coverage.eligible, 0);
    assert_eq!(report.wall.coverage.never_started, 1);
    assert_eq!(report.complete_active.coverage.never_started, 1);
    assert!(report.wall.median_ms.is_none());
}

#[test]
fn inverted_timestamps_are_invalid_not_clamped_to_zero() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_500),
            Some(1_100),
            launch("claude"),
        )],
        vec![run("e1", "r1", Some(-5))],
    );
    assert_eq!(report.wall.coverage.eligible, 1);
    assert_eq!(report.wall.coverage.invalid, 1);
    assert_eq!(report.wall.coverage.measured, 0);
    assert!(report.wall.median_ms.is_none());
    assert_eq!(report.complete_active.coverage.invalid, 1);
    assert!(report.complete_active.median_ms.is_none());
}

#[test]
fn zero_wall_is_a_measured_zero() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_100),
            launch("claude"),
        )],
        vec![run("e1", "r1", Some(0))],
    );
    assert_eq!(report.wall.median_ms, Some(0.0));
    assert_eq!(report.complete_active.median_ms, Some(0.0));
}

#[test]
fn grok_without_active_time_is_unsupported_not_missing() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("grok"),
        )],
        vec![run("e1", "r1", None)],
    );
    assert_eq!(report.complete_active.coverage.unsupported, 1);
    assert_eq!(report.complete_active.coverage.missing, 0);
    assert_eq!(report.wall.coverage.measured, 1);
}

#[test]
fn partial_active_is_a_lower_bound_not_a_complete_sample() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("claude"),
        )],
        vec![run("e1", "r1", Some(4_000)), run("e1", "r2", None)],
    );
    assert_eq!(report.complete_active.coverage.eligible, 1);
    assert_eq!(report.complete_active.coverage.partial, 1);
    assert_eq!(report.complete_active.coverage.measured, 0);
    assert!(report.complete_active.median_ms.is_none());
    assert_eq!(report.complete_active.partial_sum_ms, Some(4_000));
}

#[test]
fn resolved_driver_is_not_a_launch_tuple() {
    let report = report_of(
        vec![exec(
            "e1",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            RecordedDriver::Resolved("claude".into()),
        )],
        vec![run("e1", "r1", Some(1))],
    );
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].driver, "(none)");
    assert_eq!(report.groups[0].driver_source, DriverSource::Resolved);
    assert_eq!(
        report.groups[0].driver_label.as_deref(),
        Some("not recorded (inferred from routing)")
    );
    assert_eq!(report.caveats[0].code, CAVEAT_DRIVER_INFERRED);
    assert_eq!(report.caveats[0].executions, 1);
}

#[test]
fn failed_cancelled_and_orphaned_stay_in_the_completed_population() {
    let report = report_of(
        vec![
            exec(
                "ok",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_110),
                launch("claude"),
            ),
            exec(
                "fail",
                "task_implementation",
                "failed",
                Some(1_120),
                Some(1_140),
                launch("claude"),
            ),
            exec(
                "cancel",
                "task_implementation",
                "cancelled",
                Some(1_150),
                Some(1_160),
                launch("claude"),
            ),
            exec(
                "reap",
                "task_implementation",
                "orphaned",
                Some(1_170),
                Some(1_190),
                launch("claude"),
            ),
        ],
        vec![
            run("ok", "r1", Some(1)),
            run("fail", "r2", Some(1)),
            run("cancel", "r3", Some(1)),
            run("reap", "r4", Some(1)),
        ],
    );
    assert_eq!(report.wall.coverage.eligible, 4);
    assert_eq!(report.wall.coverage.measured, 4);
}

#[test]
fn model_and_coverage_filters_make_duration_unavailable() {
    assert!(
        duration_unavailable_reason(&[UsageFilter {
            dimension: UsageDimension::Driver,
            values: vec!["claude".into()],
        }])
        .is_none()
    );
    assert!(
        duration_unavailable_reason(&[UsageFilter {
            dimension: UsageDimension::Model,
            values: vec!["opus".into()],
        }])
        .unwrap()
        .contains("model filter")
    );
    assert!(
        duration_unavailable_reason(&[UsageFilter {
            dimension: UsageDimension::Coverage,
            values: vec!["measured".into()],
        }])
        .unwrap()
        .contains("coverage filter")
    );

    assert!(
        duration_unavailable_reason(&[UsageFilter {
            dimension: UsageDimension::ModelVendor,
            values: vec!["anthropic".into()],
        }])
        .unwrap()
        .contains("model-vendor filter")
    );
    assert!(
        duration_unavailable_reason(&[UsageFilter {
            dimension: UsageDimension::ModelVendor,
            values: vec![],
        }])
        .is_none()
    );

    let mut q = query();
    q.filters = vec![UsageFilter {
        dimension: UsageDimension::Model,
        values: vec!["opus".into()],
    }];
    let report = build_execution_duration_report(
        &q,
        &records(
            vec![exec(
                "e1",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_200),
                launch("claude"),
            )],
            vec![run("e1", "r1", Some(1))],
        ),
    );
    assert!(report.unavailable_reason.unwrap().contains("model filter"));
    assert_eq!(report.wall.coverage.measured, 0);
}

#[test]
fn driver_filter_uses_the_launch_tuple_not_resolved_routing() {
    let mut q = query();
    q.filters = vec![UsageFilter {
        dimension: UsageDimension::Driver,
        values: vec!["claude".into()],
    }];
    let report = build_execution_duration_report(
        &q,
        &records(
            vec![
                exec(
                    "launch",
                    "task_implementation",
                    "completed",
                    Some(1_100),
                    Some(1_200),
                    launch("claude"),
                ),
                exec(
                    "inferred",
                    "task_implementation",
                    "completed",
                    Some(1_100),
                    Some(1_200),
                    RecordedDriver::Resolved("claude".into()),
                ),
            ],
            vec![run("launch", "r1", Some(1)), run("inferred", "r2", Some(1))],
        ),
    );
    assert_eq!(report.wall.coverage.measured, 1);
    assert_eq!(report.groups[0].driver, "claude");
    assert_eq!(report.caveats.len(), 1);
    assert_eq!(report.caveats[0].code, CAVEAT_DRIVER_INFERRED_EXCLUDED);
    assert_eq!(report.caveats[0].executions, 1);
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.code == note::DRIVER_FILTER_EXCLUDED_INFERRED && n.detail.contains("1 execution(s)"))
    );
}

#[test]
fn harness_filter_uses_the_launch_tuple_not_resolved_routing() {
    let mut q = query();
    q.filters = vec![UsageFilter {
        dimension: UsageDimension::Harness,
        values: vec!["agy".into()],
    }];
    let report = build_execution_duration_report(
        &q,
        &records(
            vec![
                exec(
                    "launch",
                    "task_implementation",
                    "completed",
                    Some(1_100),
                    Some(1_200),
                    launch("agy-3p"),
                ),
                exec(
                    "inferred",
                    "task_implementation",
                    "completed",
                    Some(1_100),
                    Some(1_200),
                    RecordedDriver::Resolved("agy-3p".into()),
                ),
            ],
            vec![run("launch", "r1", Some(1)), run("inferred", "r2", Some(1))],
        ),
    );
    assert_eq!(report.wall.coverage.measured, 1);
    assert_eq!(report.groups[0].driver, "agy-3p");
    assert_eq!(report.caveats.len(), 1);
    assert_eq!(report.caveats[0].code, CAVEAT_DRIVER_INFERRED_EXCLUDED);
    assert_eq!(report.caveats[0].executions, 1);
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.code == note::DRIVER_FILTER_EXCLUDED_INFERRED
                && n.detail.contains("1 execution(s)")
                && n.detail.contains("harness filter"))
    );
}

#[test]
fn unproven_or_incomplete_active_time_is_partial_not_measured() {
    let report = report_of(
        vec![
            exec(
                "unproven",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_200),
                launch("claude"),
            ),
            exec(
                "incomplete",
                "task_implementation",
                "completed",
                Some(1_200),
                Some(1_300),
                launch("claude"),
            ),
        ],
        vec![
            run_with_completeness("unproven", "r1", Some(4_000), None),
            run_with_completeness("incomplete", "r2", Some(3_000), Some(false)),
        ],
    );
    assert_eq!(report.complete_active.coverage.eligible, 2);
    assert_eq!(report.complete_active.coverage.measured, 0);
    assert_eq!(report.complete_active.coverage.partial, 2);
    assert!(report.complete_active.median_ms.is_none());
    assert_eq!(report.complete_active.partial_sum_ms, Some(7_000));
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.code == note::ACTIVE_COMPLETENESS_UNPROVEN && n.detail.contains("1 execution(s)"))
    );
}

#[test]
fn outcome_breakdown_tracks_mixed_outcomes_including_no_run_and_never_started_failures() {
    let mut never_started_fail = exec(
        "fail_never",
        "task_implementation",
        "failed",
        None,
        None,
        launch("claude"),
    );
    never_started_fail.execution_launch_failed = true;
    let report = report_of(
        vec![
            exec(
                "ok",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_160),
                launch("claude"),
            ),
            exec(
                "fail_no_run",
                "task_implementation",
                "failed",
                Some(1_100),
                Some(1_110),
                launch("claude"),
            ),
            never_started_fail,
            exec(
                "cancel",
                "task_implementation",
                "cancelled",
                Some(1_100),
                Some(1_120),
                launch("claude"),
            ),
            exec(
                "reap",
                "task_implementation",
                "orphaned",
                Some(1_100),
                Some(1_140),
                launch("claude"),
            ),
        ],
        vec![run("ok", "r1", Some(5_000))],
    );
    assert_eq!(report.outcomes.len(), 5);
    let by_reason: std::collections::HashMap<&str, &boss_protocol::ExecutionDurationOutcome> =
        report.outcomes.iter().map(|o| (o.end_reason.as_str(), o)).collect();
    let ok = by_reason["completed:undeclared"];
    assert_eq!(ok.executions, 1);
    assert_eq!(ok.wall.coverage.eligible, 1);
    assert_eq!(ok.wall.coverage.measured, 1);
    assert_eq!(ok.wall.median_ms, Some(60_000.0));

    let fail_started = by_reason["failed:other"];
    assert_eq!(fail_started.executions, 1);
    assert_eq!(fail_started.wall.coverage.eligible, 1);
    assert_eq!(fail_started.wall.median_ms, Some(10_000.0));

    let fail_never = by_reason["failed:pre_start"];
    assert_eq!(fail_never.executions, 1);
    assert_eq!(fail_never.wall.coverage.eligible, 0);
    assert_eq!(fail_never.wall.coverage.never_started, 1);
    assert!(fail_never.wall.median_ms.is_none());

    let cancel = by_reason["cancelled:other"];
    assert_eq!(cancel.executions, 1);
    assert_eq!(cancel.wall.median_ms, Some(20_000.0));

    let reap = by_reason["orphaned:other"];
    assert_eq!(reap.executions, 1);
    assert_eq!(reap.wall.median_ms, Some(40_000.0));

    // Per-group outcomes match for the single group.
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].outcomes, report.outcomes);
}

#[test]
fn resolved_and_unknown_driver_groups_have_distinct_labels() {
    let report = report_of(
        vec![
            exec(
                "res",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_120),
                RecordedDriver::Resolved("claude".into()),
            ),
            exec(
                "unk",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_140),
                RecordedDriver::Unknown,
            ),
        ],
        Vec::new(),
    );
    assert_eq!(report.groups.len(), 2);
    assert_eq!(report.groups[0].driver_source, DriverSource::Resolved);
    assert_eq!(
        report.groups[0].driver_label.as_deref(),
        Some("not recorded (inferred from routing)")
    );
    assert_eq!(report.groups[1].driver_source, DriverSource::Unknown);
    assert_eq!(report.groups[1].driver_label.as_deref(), Some("not recorded (unknown)"));
    assert_ne!(report.groups[0].driver_label, report.groups[1].driver_label);
}

#[test]
fn pending_executions_are_distinct_from_terminal_never_started() {
    let report = report_of(
        vec![
            exec("queued", "task_implementation", "queued", None, None, launch("claude")),
            exec(
                "failed_pre_start",
                "task_implementation",
                "failed",
                None,
                None,
                launch("claude"),
            ),
        ],
        Vec::new(),
    );
    assert_eq!(report.wall.coverage.eligible, 0);
    assert_eq!(report.wall.coverage.pending, 1);
    assert_eq!(report.wall.coverage.never_started, 1);
    assert_eq!(report.complete_active.coverage.pending, 1);
    assert_eq!(report.complete_active.coverage.never_started, 1);
}

#[test]
fn invalid_censored_age_still_sets_censored_count_on_censored_age_coverage() {
    let mut q = query();
    q.generated_at_epoch_s = 1_000;
    let report = build_execution_duration_report(
        &q,
        &records(
            vec![exec(
                "live_future",
                "task_implementation",
                "running",
                Some(1_500),
                None,
                launch("claude"),
            )],
            Vec::new(),
        ),
    );
    assert_eq!(report.wall.coverage.censored, 1);
    assert_eq!(report.censored_age.coverage.eligible, 1);
    assert_eq!(report.censored_age.coverage.censored, 1);
    assert_eq!(report.censored_age.coverage.invalid, 1);
    assert_eq!(report.censored_age.coverage.measured, 0);
}

#[test]
fn driver_filter_exclusion_note_ignores_other_drivers_and_other_filter_mismatches() {
    let mut q = query();
    q.filters = vec![
        UsageFilter {
            dimension: UsageDimension::Driver,
            values: vec!["claude".into()],
        },
        UsageFilter {
            dimension: UsageDimension::ExecutionKind,
            values: vec!["task_implementation".into()],
        },
    ];
    let report = build_execution_duration_report(
        &q,
        &records(
            vec![
                exec(
                    "other_driver",
                    "task_implementation",
                    "completed",
                    Some(1_100),
                    Some(1_200),
                    RecordedDriver::Resolved("codex".into()),
                ),
                exec(
                    "other_kind",
                    "pr_review",
                    "completed",
                    Some(1_100),
                    Some(1_200),
                    RecordedDriver::Resolved("claude".into()),
                ),
            ],
            Vec::new(),
        ),
    );
    assert!(report.caveats.is_empty());
    assert!(
        report
            .notes
            .iter()
            .all(|n| n.code != note::DRIVER_FILTER_EXCLUDED_INFERRED)
    );
}

#[test]
fn rows_report_carries_duration_and_older_json_decodes_without_it() {
    let built = build_usage_rows_report(&query(), &UsageWindowRecords::default(), None);
    let duration = built.duration.as_ref().expect("rows report includes duration");
    assert_eq!(duration.window_basis, DurationWindowBasis::ExecutionFirstStart);

    let mut json = serde_json::to_value(&built).unwrap();
    json.as_object_mut().unwrap().remove("duration");
    let decoded: boss_protocol::TokenUsageRowsReport = serde_json::from_value(json).unwrap();
    assert!(decoded.duration.is_none());
}

fn run_with_timing(
    execution_id: &str,
    run_id: &str,
    active: Option<i64>,
    timing: boss_protocol::RunActiveTiming,
) -> UsageDurationRunRecord {
    UsageDurationRunRecord::builder()
        .execution_id(execution_id)
        .run_id(run_id)
        .maybe_agent_active_ms(active)
        .active_time_complete(timing.complete)
        .active_timing(timing)
        .build()
}

#[test]
fn sleep_clean_active_keeps_raw_totals_unchanged_and_separates_sleep_overlap_unknown_and_incomplete() {
    use boss_protocol::{ActiveSleepOverlap, ActiveTimingUnknownReason, RunActiveTiming};

    let clean_timing = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Clean)
        .turns_measured(2)
        .turns_sleep_clean(2)
        .turns_nested(1)
        .build();
    let overlap_timing = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Confirmed)
        .turns_measured(1)
        .turns_sleep_overlap_confirmed(1)
        .turn_suspended_min_ms(60_000)
        .turn_suspended_max_ms(60_000)
        .build();
    let absent_bounds_timing = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Unknown)
        .turns_measured(1)
        .turns_sleep_overlap_unknown(1)
        .turns_absent_bounds(1)
        .unknown_reasons(vec![ActiveTimingUnknownReason::AbsentBounds])
        .build();
    let partial_bracket_timing = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Unknown)
        .turns_measured(1)
        .turns_sleep_overlap_unknown(1)
        .turns_partial_sleep_bracket(1)
        .unknown_reasons(vec![ActiveTimingUnknownReason::PartialSleepBracket])
        .build();
    let discontinuity_timing = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Unknown)
        .turns_measured(1)
        .turns_sleep_overlap_unknown(1)
        .unknown_reasons(vec![ActiveTimingUnknownReason::Discontinuity])
        .build();
    let incomplete_timing = RunActiveTiming::builder()
        .complete(false)
        .sleep_overlap(ActiveSleepOverlap::Clean)
        .turns_measured(1)
        .turns_sleep_clean(1)
        .turns_incomplete(1)
        .build();

    let executions = vec![
        exec(
            "clean",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("claude"),
        ),
        exec(
            "overlap",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_300),
            launch("claude"),
        ),
        exec(
            "absent",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("claude"),
        ),
        exec(
            "partial_b",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("claude"),
        ),
        exec(
            "disc",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("claude"),
        ),
        exec(
            "incomplete",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("claude"),
        ),
        exec(
            "grok",
            "task_implementation",
            "completed",
            Some(1_100),
            Some(1_200),
            launch("grok"),
        ),
    ];
    // Notice `clean` has summed active 120_000ms > 100_000ms wall (nested subagent workload): never capped.
    let duration_runs = vec![
        run_with_timing("clean", "r_clean", Some(120_000), clean_timing),
        run_with_timing("overlap", "r_overlap", Some(180_000), overlap_timing),
        run_with_timing("absent", "r_absent", Some(10_000), absent_bounds_timing),
        run_with_timing("partial_b", "r_pb", Some(20_000), partial_bracket_timing),
        run_with_timing("disc", "r_disc", Some(30_000), discontinuity_timing),
        run_with_timing("incomplete", "r_inc", Some(5_000), incomplete_timing),
        run_with_completeness("grok", "r_grok", None, None),
    ];

    let mut recs = records(executions, duration_runs);
    recs.host_timing_since_epoch_s = Some(1_000);
    let report = build_execution_duration_report(&query(), &recs);

    // Raw complete_active preserves all 5 complete provider totals unchanged.
    assert_eq!(report.complete_active.coverage.eligible, 7);
    assert_eq!(report.complete_active.coverage.measured, 5);
    assert_eq!(report.complete_active.coverage.partial, 1);
    assert_eq!(report.complete_active.coverage.unsupported, 1);
    assert_eq!(report.complete_active.coverage.excluded, 0);
    assert_eq!(report.complete_active.sum_ms, Some(360_000));
    assert_eq!(report.complete_active.partial_sum_ms, Some(5_000));

    // Sleep-clean active accepts only `clean` (120_000ms) and accounts for every eligible execution.
    let sleep_clean = report.sleep_clean_active.as_ref().expect("sleep_clean_active");
    assert_eq!(sleep_clean.metric, DurationMetric::SleepCleanActive);
    assert_eq!(sleep_clean.median_ms, Some(120_000.0));
    assert_eq!(sleep_clean.sum_ms, Some(120_000));
    let cov = &sleep_clean.coverage;
    assert_eq!(cov.eligible, 7);
    assert_eq!(cov.measured, 1);
    assert_eq!(cov.excluded, 1, "confirmed sleep overlap counted in excluded");
    assert_eq!(cov.missing, 1, "absent bounds counted in missing");
    assert_eq!(
        cov.partial, 2,
        "partial sleep bracket + incomplete turns counted in partial"
    );
    assert_eq!(cov.invalid, 1, "clock discontinuity counted in invalid");
    assert_eq!(cov.unsupported, 1, "grok counted in unsupported");
    assert_eq!(
        cov.measured + cov.excluded + cov.missing + cov.partial + cov.unsupported + cov.invalid,
        cov.eligible
    );

    let summary = report.active_timing.as_ref().expect("active_timing summary");
    assert_eq!(summary.executions_sleep_clean, 1);
    assert_eq!(summary.executions_sleep_overlap_confirmed, 1);
    assert_eq!(summary.executions_sleep_overlap_unknown, 3);
    assert_eq!(summary.executions_incomplete_turns, 1);
    assert_eq!(summary.executions_with_nested_turns, 1);
    assert_eq!(summary.complete_active_excluded_from_sleep_clean, 4);
    assert_eq!(summary.turns_measured, 7);
    assert_eq!(summary.turns_sleep_clean, 3);
    assert_eq!(summary.turns_sleep_overlap_confirmed, 1);
    assert_eq!(summary.turns_sleep_overlap_unknown, 3);
    assert_eq!(summary.turns_absent_bounds, 1);
    assert_eq!(summary.turns_partial_sleep_bracket, 1);
    assert_eq!(summary.turns_incomplete, 1);
    assert_eq!(summary.turns_nested, 1);

    // Caveats and notes surface overlap, unknown timing, and incomplete turns.
    assert!(
        report
            .caveats
            .iter()
            .any(|c| c.code == crate::duration::CAVEAT_ACTIVE_SLEEP_OVERLAP && c.executions == 1)
    );
    assert!(
        report
            .caveats
            .iter()
            .any(|c| c.code == crate::duration::CAVEAT_ACTIVE_SLEEP_UNKNOWN && c.executions == 3)
    );
    assert!(
        report
            .caveats
            .iter()
            .any(|c| c.code == crate::duration::CAVEAT_ACTIVE_TURNS_INCOMPLETE && c.executions == 1)
    );
    assert!(report.notes.iter().any(|n| n.code == note::ACTIVE_SLEEP_OVERLAP));
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.code == note::ACTIVE_SLEEP_UNKNOWN && n.detail.contains("absent")
                || n.code == note::ACTIVE_SLEEP_UNKNOWN && n.detail.contains("without genuine start/end bounds"))
    );
    assert!(report.notes.iter().any(|n| n.code == note::ACTIVE_TURNS_INCOMPLETE));
}

#[test]
fn multi_run_execution_requires_every_run_clean_to_enter_sleep_clean_active() {
    use boss_protocol::{ActiveSleepOverlap, ActiveTimingUnknownReason, RunActiveTiming};

    let clean = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Clean)
        .turns_measured(1)
        .turns_sleep_clean(1)
        .build();
    let overlap = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Confirmed)
        .turns_measured(1)
        .turns_sleep_overlap_confirmed(1)
        .build();
    let unknown = RunActiveTiming::builder()
        .complete(true)
        .sleep_overlap(ActiveSleepOverlap::Unknown)
        .turns_measured(1)
        .turns_sleep_overlap_unknown(1)
        .turns_absent_bounds(1)
        .unknown_reasons(vec![ActiveTimingUnknownReason::AbsentBounds])
        .build();

    let mut recs = records(
        vec![
            exec(
                "both_clean",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_200),
                launch("claude"),
            ),
            exec(
                "one_overlap",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_200),
                launch("claude"),
            ),
            exec(
                "one_unknown",
                "task_implementation",
                "completed",
                Some(1_100),
                Some(1_200),
                launch("claude"),
            ),
        ],
        vec![
            run_with_timing("both_clean", "r1", Some(1_000), clean.clone()),
            run_with_timing("both_clean", "r2", Some(2_000), clean.clone()),
            run_with_timing("one_overlap", "r3", Some(1_000), clean.clone()),
            run_with_timing("one_overlap", "r4", Some(9_000), overlap),
            run_with_timing("one_unknown", "r5", Some(1_000), clean),
            run_with_timing("one_unknown", "r6", Some(3_000), unknown),
        ],
    );
    recs.host_timing_since_epoch_s = Some(1_000);
    let report = build_execution_duration_report(&query(), &recs);

    assert_eq!(report.complete_active.coverage.measured, 3);
    assert_eq!(report.complete_active.sum_ms, Some(17_000));
    let clean_stat = report.sleep_clean_active.as_ref().unwrap();
    assert_eq!(clean_stat.coverage.measured, 1);
    assert_eq!(clean_stat.coverage.excluded, 1);
    assert_eq!(clean_stat.coverage.missing, 1);
    assert_eq!(clean_stat.median_ms, Some(3_000.0));
}

#[test]
fn run_usage_rows_expose_active_sleep_and_incomplete_turn_caveats() {
    use boss_protocol::{ActiveSleepOverlap, ActiveTimingUnknownReason, RunActiveTiming};

    let run = UsageRunRecord::builder()
        .run_id("r1")
        .run_status("completed")
        .run_created_at_epoch_s(1_100)
        .run_host_id("local")
        .execution_id("e1")
        .work_item_id("t1")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .execution_created_at_epoch_s(1_100)
        .agent_active_ms(4_000)
        .input_tokens(10)
        .output_tokens(5)
        .cache_creation_tokens(0)
        .cache_read_tokens(0)
        .driver(launch("claude"))
        .active_timing(
            RunActiveTiming::builder()
                .complete(false)
                .sleep_overlap(ActiveSleepOverlap::Confirmed)
                .turns_measured(2)
                .turns_sleep_overlap_confirmed(1)
                .turns_sleep_overlap_unknown(1)
                .turns_absent_bounds(1)
                .turns_incomplete(1)
                .unknown_reasons(vec![ActiveTimingUnknownReason::AbsentBounds])
                .build(),
        )
        .build();
    let mut recs = records(Vec::new(), Vec::new());
    recs.runs = vec![run];
    let report = build_usage_rows_report(&query(), &recs, None);
    let row = &report.tasks[0].executions[0].runs[0];
    assert!(row.active_timing.is_some());
    assert!(
        row.caveats
            .iter()
            .any(|c| c.code == crate::classify::caveat::ACTIVE_SLEEP_OVERLAP)
    );
    assert!(
        row.caveats
            .iter()
            .any(|c| c.code == crate::classify::caveat::ACTIVE_TURNS_INCOMPLETE)
    );
    assert!(
        report
            .coverage
            .by_caveat
            .iter()
            .any(|c| c.code == crate::classify::caveat::ACTIVE_SLEEP_OVERLAP && c.runs == 1)
    );
}
