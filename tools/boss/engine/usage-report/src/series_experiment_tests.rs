//! Series grouped by experiment arm and pipeline stage: the report behind the
//! Over time tab's experiment comparison.

use std::collections::BTreeMap;

use boss_protocol::{UsageBucketWidth, UsageDimension, UsageFilter};

use super::*;

const DAY: i64 = 86_400;
/// Aligned to UTC midnight (`1_790_035_200 % 86_400 == 0`, 2026-09-22T00:00:00Z).
const DAY0: i64 = 1_790_035_200;
const CAPTURE_START: i64 = 1_785_144_180;

fn query(group_by: UsageDimension, experiment: Option<&str>) -> UsageSeriesQuery {
    UsageSeriesQuery::builder()
        .since_epoch_s(DAY0)
        .until_epoch_s(DAY0 + 2 * DAY)
        .generated_at_epoch_s(DAY0 + 2 * DAY)
        .capture_start_epoch_s(CAPTURE_START)
        .completed_at_start_epoch_s(1_782_805_232)
        .reasoning_start_epoch_s(0)
        .retention_max_age_secs(14 * DAY)
        .bucket(UsageBucketWidth::Day)
        .group_by(group_by)
        .maybe_experiment(experiment)
        .build()
}

fn run(id: &str, kind: &str, created: i64, input: i64, arms: Option<&str>) -> UsageRunRecord {
    let mut record = UsageRunRecord::builder()
        .run_id(id)
        .run_status("completed")
        .run_created_at_epoch_s(created)
        .run_host_id("local")
        .execution_id(format!("exec_{id}"))
        .work_item_id(format!("item_{id}"))
        .execution_kind(kind)
        .execution_status("completed")
        .execution_created_at_epoch_s(created)
        .driver(RecordedDriver::LaunchTuple("claude".into()))
        .build();
    record.input_tokens = Some(input);
    record.output_tokens = Some(0);
    record.cache_creation_tokens = Some(0);
    record.cache_read_tokens = Some(0);
    record.experiment_arms = arms.map(str::to_owned);
    record
}

fn finished(run: &UsageRunRecord, at: i64) -> UsageExecutionRecord {
    let mut record = UsageExecutionRecord::builder()
        .execution_id(run.execution_id.clone())
        .work_item_id(run.work_item_id.clone())
        .execution_kind(run.execution_kind.clone())
        .execution_status("completed")
        .execution_created_at_epoch_s(at - 60)
        .execution_finished_at_epoch_s(at)
        .driver(RecordedDriver::LaunchTuple("claude".into()))
        .build();
    record.experiment_arms = run.experiment_arms.clone();
    record
}

/// Two day buckets. Day 0 has both arms; day 1 has both arms plus a run from
/// an execution with an empty arm set and one with no launch record.
fn records() -> UsageSeriesRecords {
    const ALPHA_T: &str = r#"{"alpha":"treatment","beta":"control"}"#;
    const ALPHA_C: &str = r#"{"alpha":"control"}"#;
    let runs = vec![
        run("t0", "task_implementation", DAY0 + 100, 3_000, Some(ALPHA_T)),
        run("c0", "task_implementation", DAY0 + 200, 1_000, Some(ALPHA_C)),
        run("t1", "task_implementation", DAY0 + DAY + 100, 2_000, Some(ALPHA_T)),
        run("c1", "task_implementation", DAY0 + DAY + 200, 500, Some(ALPHA_C)),
        run("e1", "task_implementation", DAY0 + DAY + 300, 700, Some("{}")),
        run("n1", "task_implementation", DAY0 + DAY + 400, 900, None),
    ];
    let finished_executions = vec![
        finished(&runs[0], DAY0 + 300),
        finished(&runs[1], DAY0 + 400),
        finished(&runs[2], DAY0 + DAY + 500),
    ];
    UsageSeriesRecords {
        runs,
        finished_executions,
        tasks: Vec::new(),
    }
}

fn tokens_by_bucket(report: &boss_protocol::TokenUsageSeriesReport) -> Vec<BTreeMap<String, i64>> {
    report
        .buckets
        .iter()
        .map(|bucket| {
            bucket
                .cells
                .iter()
                .filter(|cell| cell.measurement.runs_measured > 0)
                .map(|cell| (cell.group.clone(), cell.measurement.total_tokens))
                .collect()
        })
        .collect()
}

#[test]
fn grouping_by_experiment_arm_returns_each_arm_per_bucket() {
    let report = build_usage_series_report(&query(UsageDimension::ExperimentArm, Some("alpha")), &records(), None);
    assert_eq!(report.group_by, Some(UsageDimension::ExperimentArm));
    assert_eq!(
        tokens_by_bucket(&report),
        vec![
            [("treatment", 3_000), ("control", 1_000)]
                .map(|(group, tokens)| (group.to_owned(), tokens))
                .into(),
            [
                ("treatment", 2_000),
                ("control", 500),
                ("not_enrolled", 700),
                ("not_recorded", 900),
            ]
            .map(|(group, tokens)| (group.to_owned(), tokens))
            .into(),
        ]
    );
    // Engine-owned labels equal the arm values the rows report uses.
    for group in &report.groups {
        assert_eq!(report.group_labels.get(group), Some(group), "label for {group}");
    }
    // Normalizer ratios are engine-computed per cell, not derived by a client.
    let day1 = &report.buckets[1].cells;
    let control = day1.iter().find(|cell| cell.group == "control").unwrap();
    assert_eq!(control.ratios.tokens_per_run, Some(500.0));
}

#[test]
fn rows_outside_the_selected_experiment_are_labelled_not_dropped() {
    // `beta` is recorded only on the treatment runs, so every other run is
    // either enrolled in nothing (`not_enrolled`) or has no launch record.
    let report = build_usage_series_report(&query(UsageDimension::ExperimentArm, Some("beta")), &records(), None);
    let total: i64 = tokens_by_bucket(&report).iter().flat_map(BTreeMap::values).sum();
    assert_eq!(total, 3_000 + 1_000 + 2_000 + 500 + 700 + 900, "no run is dropped");
    let day0 = &tokens_by_bucket(&report)[0];
    assert_eq!(day0.get("control"), Some(&3_000), "beta control is the t0 run");
    assert_eq!(day0.get("not_enrolled"), Some(&1_000));
    let day1 = &tokens_by_bucket(&report)[1];
    assert_eq!(day1.get("control"), Some(&2_000), "beta control is the t1 run");
    assert_eq!(day1.get("not_recorded"), Some(&900));
    assert_eq!(day1.get("not_enrolled"), Some(&(500 + 700)));
}

#[test]
fn execution_counts_follow_the_selected_experiment_arm() {
    let report = build_usage_series_report(&query(UsageDimension::ExperimentArm, Some("alpha")), &records(), None);
    let completed = |bucket: usize, group: &str| {
        report.buckets[bucket]
            .cells
            .iter()
            .find(|cell| cell.group == group)
            .map(|cell| cell.executions_completed)
    };
    assert_eq!((completed(0, "treatment"), completed(0, "control")), (Some(1), Some(1)));
    assert_eq!(completed(1, "treatment"), Some(1));
    assert_eq!(completed(1, "control"), Some(0));
}

#[test]
fn observed_experiments_are_window_wide_and_ignore_filters() {
    let mut filtered = query(UsageDimension::ExperimentArm, Some("alpha"));
    filtered.filters = vec![UsageFilter {
        dimension: UsageDimension::ExperimentArm,
        values: vec!["treatment".to_owned()],
    }];
    let unfiltered = build_usage_series_report(&query(UsageDimension::ExperimentArm, None), &records(), None);
    let report = build_usage_series_report(&filtered, &records(), None);
    assert_eq!(report.observed_experiments, unfiltered.observed_experiments);
    let keys: Vec<_> = report
        .observed_experiments
        .iter()
        .map(|e| e.experiment.as_str())
        .collect();
    assert_eq!(keys, ["alpha", "beta"]);
    let alpha = &report.observed_experiments[0];
    let arm = |name: &str| alpha.arms.iter().find(|a| a.arm == name).map(|a| a.runs);
    assert_eq!(
        (
            arm("treatment"),
            arm("control"),
            arm("not_enrolled"),
            arm("not_recorded")
        ),
        (Some(2), Some(2), Some(1), Some(1))
    );
    // The filter still narrows the cells to the treatment arm.
    assert_eq!(report.groups, vec!["treatment"]);
}

#[test]
fn without_a_selected_experiment_groups_are_whole_recorded_sets() {
    let report = build_usage_series_report(&query(UsageDimension::ExperimentArm, None), &records(), None);
    assert!(
        report
            .groups
            .contains(&r#"{"alpha":"treatment","beta":"control"}"#.to_owned())
    );
    assert!(report.groups.contains(&"not_recorded".to_owned()));
}

#[test]
fn grouping_by_pipeline_stage_uses_engine_stage_values_per_bucket() {
    let mut runs = records().runs;
    runs.push(run("r0", "pr_review", DAY0 + 500, 400, Some("{}")));
    let recs = UsageSeriesRecords {
        runs,
        finished_executions: Vec::new(),
        tasks: Vec::new(),
    };
    let report = build_usage_series_report(&query(UsageDimension::PipelineStage, None), &recs, None);
    let day0 = &tokens_by_bucket(&report)[0];
    assert_eq!(day0.get("filed_work"), Some(&4_000));
    assert_eq!(day0.get("pre_merge_review"), Some(&400));
}
