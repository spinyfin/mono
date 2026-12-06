//! Duration aggregation: denominators, censoring, launch-driver attribution.

use boss_protocol::{
    DriverSource, DurationMetric, DurationSampleUnit, DurationWindowBasis, UsageDimension, UsageFilter,
};

use super::*;
use crate::duration::{CAVEAT_DRIVER_INFERRED, duration_unavailable_reason, note, quantiles};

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
    assert!(report.wall_excl_sleep.is_none());
    assert_eq!(report.notes[0].code, note::SLEEP_CORRECTION_UNAVAILABLE);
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
    assert_eq!(report.caveats[0].code, CAVEAT_DRIVER_INFERRED);
    assert_eq!(report.caveats[0].runs, 1);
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
