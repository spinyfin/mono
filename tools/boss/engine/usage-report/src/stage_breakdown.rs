//! The stage-breakdown builder: projected records in, spend by pipeline stage
//! and driver out.
//!
//! It classifies, prices and folds exactly as [`crate::rows`] does (same
//! classifier, same [`crate::fold::RunFold`], same coverage), but it groups
//! into a compact stage-by-driver table instead of a task tree and applies no
//! run cap. The rows builder keeps only the most recent
//! [`crate::rows::DEFAULT_RUN_CAP`] runs, which would silently understate a
//! long window's older stages; this report aggregates every run in the window.

use std::collections::{BTreeMap, HashMap};

use boss_protocol::{
    CostMeasurement, TokenUsageStageBreakdownReport, UsageDimension, UsageStageBucketRow, UsageStageDriverRow,
    UsageStageRow,
};

use crate::classify::{ClassifyContext, RunFacts, UsdEstimator, dimension_value, finalize_kept};
use crate::record::{UsageTaskRecord, UsageWindowRecords};
use crate::rows::{UsageRowsQuery, classify_in_window, coverage, driver_coverage, measure, pricing_gaps};
use crate::waste::build_waste_breakdown;

/// Bucket ids in lifecycle order.
const BUCKETS: [&str; 7] = [
    "implementation",
    "revisions",
    "review",
    "coordinator",
    "post-merge-follow-ups",
    "utility-calls",
    "other",
];

/// The bucket a pipeline stage is shown under. Unlisted stages are `other`.
fn bucket_of(stage: &str) -> &'static str {
    match stage {
        "filed_work" | "progression_minted_work" => "implementation",
        "review_finding_revision" | "conflict_revision" | "ci_fix_revision" => "revisions",
        "pre_merge_review" | "post_merge_review" | "review_guide" | "review_supervisor" => "review",
        "coordinator_session" => "coordinator",
        "post_merge_follow_up" => "post-merge-follow-ups",
        "utility_call" => "utility-calls",
        _ => "other",
    }
}

/// `part`'s measured tokens as a fraction of `whole`'s. Unknown (`None`) when
/// `part` measured nothing or `whole` has no tokens, never a zero share.
pub(crate) fn share(part: &CostMeasurement, whole: &CostMeasurement) -> Option<f64> {
    (part.runs_measured > 0 && whole.total_tokens > 0).then(|| part.total_tokens as f64 / whole.total_tokens as f64)
}

/// Builds the stage breakdown. `pricer` is `Some` exactly when the caller
/// asked for a USD estimate. Only the window, estimate and capture-boundary
/// fields of `query` apply; filters, grouping and the run cap do not.
pub fn build_usage_stage_breakdown_report(
    query: &UsageRowsQuery,
    records: &UsageWindowRecords,
    pricer: Option<&dyn UsdEstimator>,
) -> TokenUsageStageBreakdownReport {
    let want_usd = pricer.is_some();
    let tasks: HashMap<&str, &UsageTaskRecord> =
        records.tasks.iter().map(|task| (task.task_id.as_str(), task)).collect();
    let ctx = ClassifyContext {
        capture_start_epoch_s: query.capture_start_epoch_s,
        pricer,
    };
    let mut in_window = classify_in_window(query, records, &tasks);
    for facts in &mut in_window {
        finalize_kept(facts, &ctx);
    }
    let kept: Vec<&RunFacts<'_>> = in_window.iter().collect();

    // stage value → (driver value → (driver label, runs)).
    type DriverRuns<'a> = BTreeMap<&'a str, (&'a str, Vec<&'a RunFacts<'a>>)>;
    let mut by_stage: BTreeMap<&str, DriverRuns<'_>> = BTreeMap::new();
    for facts in &kept {
        let (stage, _) = dimension_value(facts, UsageDimension::PipelineStage);
        let (driver, label) = dimension_value(facts, UsageDimension::Driver);
        by_stage
            .entry(stage)
            .or_default()
            .entry(driver)
            .or_insert_with(|| (label, Vec::new()))
            .1
            .push(facts);
    }

    let overall = measure(&kept);
    let mut bucket_runs: HashMap<&str, Vec<&RunFacts<'_>>> = HashMap::new();
    let mut stages: Vec<UsageStageRow> = by_stage
        .into_iter()
        .filter(|(_, drivers)| {
            // A stage that only has event-only coordinator slices carries no
            // token-measurement unit; it is not a row.
            drivers
                .values()
                .any(|(_, runs)| runs.iter().any(|facts| facts.contributes_token_coverage()))
        })
        .map(|(stage, drivers)| {
            let all: Vec<&RunFacts<'_>> = drivers.values().flat_map(|(_, runs)| runs.iter().copied()).collect();
            let measurement = measure(&all);
            bucket_runs.entry(bucket_of(stage)).or_default().extend(&all);
            let mut driver_rows: Vec<UsageStageDriverRow> = drivers
                .into_iter()
                .map(|(driver, (label, runs))| {
                    let driver_measurement = measure(&runs);
                    UsageStageDriverRow {
                        driver: driver.to_owned(),
                        label: label.to_owned(),
                        share_of_stage_tokens: share(&driver_measurement, &measurement),
                        measurement: driver_measurement,
                    }
                })
                .collect();
            driver_rows.sort_by(|a, b| {
                b.measurement
                    .total_tokens
                    .cmp(&a.measurement.total_tokens)
                    .then_with(|| a.driver.cmp(&b.driver))
            });
            UsageStageRow {
                stage: stage.to_owned(),
                share_of_total_tokens: share(&measurement, &overall),
                measurement,
                drivers: driver_rows,
            }
        })
        .collect();
    stages.sort_by(|a, b| {
        b.measurement
            .total_tokens
            .cmp(&a.measurement.total_tokens)
            .then_with(|| a.stage.cmp(&b.stage))
    });

    let buckets: Vec<UsageStageBucketRow> = BUCKETS
        .into_iter()
        .filter_map(|bucket| {
            let runs = bucket_runs.get(bucket)?;
            let measurement = measure(runs);
            Some(UsageStageBucketRow {
                bucket: bucket.to_owned(),
                stages: stages
                    .iter()
                    .filter(|row| bucket_of(&row.stage) == bucket)
                    .map(|row| row.stage.clone())
                    .collect(),
                share_of_total_tokens: share(&measurement, &overall),
                measurement,
            })
        })
        .collect();

    let waste = build_waste_breakdown(&kept, &tasks, &records.chain_executions, &overall);
    let gaps = pricing_gaps(&kept);
    let mut coverage = coverage(query, &kept, &gaps, want_usd);
    if let Some(pricer) = pricer {
        coverage.by_driver = driver_coverage(query.capture_start_epoch_s, &kept, pricer);
    }
    TokenUsageStageBreakdownReport::builder()
        .capture_start_epoch_s(query.capture_start_epoch_s)
        .coverage(coverage)
        .generated_at_epoch_s(query.generated_at_epoch_s)
        .overall(overall)
        .since_epoch_s(query.since_epoch_s)
        .spans_capture_boundary(query.since_epoch_s < query.capture_start_epoch_s)
        .until_epoch_s(query.until_epoch_s)
        .pricing_gaps(gaps.into_iter().collect())
        .stages(stages)
        .buckets(buckets)
        .waste(waste)
        .build()
}

/// The stage-breakdown builder's rules, over plain records.
#[cfg(test)]
mod tests {
    use boss_protocol::{CREATED_VIA_MERGE_CONFLICT_PREFIX, TokenUsageStageBreakdownReport};

    use crate::*;

    const CAPTURE_START: i64 = 1_785_144_180;
    const BASE_EPOCH_S: i64 = 1_790_000_000;

    fn query() -> UsageRowsQuery {
        UsageRowsQuery::builder()
            .since_epoch_s(BASE_EPOCH_S - 100)
            .until_epoch_s(BASE_EPOCH_S + 100_000)
            .generated_at_epoch_s(BASE_EPOCH_S + 100_000)
            .capture_start_epoch_s(CAPTURE_START)
            .retention_max_age_secs(14 * 86_400)
            .build()
    }

    /// A completed filed-work run for `item` on `driver`, with `total` tokens
    /// recorded as output only (`Some(0)` elsewhere), or none when `total` is `None`.
    fn run(id: &str, item: &str, driver: &str, total: Option<i64>) -> UsageRunRecord {
        let mut record = UsageRunRecord::builder()
            .run_id(id)
            .run_status("completed")
            .run_created_at_epoch_s(BASE_EPOCH_S)
            .run_host_id("local")
            .execution_id(format!("e_{id}"))
            .work_item_id(item)
            .execution_kind("task_implementation")
            .execution_status("completed")
            .execution_created_at_epoch_s(BASE_EPOCH_S)
            .driver(RecordedDriver::LaunchTuple(driver.to_owned()))
            .build();
        if let Some(total) = total {
            record.input_tokens = Some(0);
            record.output_tokens = Some(total);
            record.cache_creation_tokens = Some(0);
            record.cache_read_tokens = Some(0);
        }
        record
    }

    fn task(id: &str, created_via: Option<&str>) -> UsageTaskRecord {
        let mut record = UsageTaskRecord::builder()
            .task_id(id)
            .name(format!("task {id}"))
            .kind("task")
            .status("done")
            .product_id("prod_a")
            .product_name("Product A")
            .chain_root_id(id)
            .run_count_all_time(1)
            .build();
        record.created_via = created_via.map(str::to_owned);
        record
    }

    fn records(runs: Vec<UsageRunRecord>, tasks: Vec<UsageTaskRecord>) -> UsageWindowRecords {
        UsageWindowRecords {
            runs,
            tasks,
            ..Default::default()
        }
    }

    fn build(records: &UsageWindowRecords) -> TokenUsageStageBreakdownReport {
        build_usage_stage_breakdown_report(&query(), records, None)
    }

    fn stage<'a>(report: &'a TokenUsageStageBreakdownReport, name: &str) -> &'a boss_protocol::UsageStageRow {
        report.stages.iter().find(|row| row.stage == name).unwrap_or_else(|| {
            panic!(
                "no {name} stage in {:?}",
                report.stages.iter().map(|s| &s.stage).collect::<Vec<_>>()
            )
        })
    }

    #[test]
    fn stages_are_ordered_by_spend_and_split_by_driver_without_losing_a_token() {
        let report = build(&records(
            vec![
                run("r1", "t_filed", "claude", Some(300)),
                run("r2", "t_filed", "codex", Some(500)),
                run("r3", "t_conflict", "codex", Some(100)),
            ],
            vec![
                task("t_filed", None),
                task("t_conflict", Some(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}c1"))),
            ],
        ));

        let names: Vec<&str> = report.stages.iter().map(|row| row.stage.as_str()).collect();
        assert_eq!(names, ["filed_work", "conflict_revision"]);

        let filed = stage(&report, "filed_work");
        let drivers: Vec<(&str, i64)> = filed
            .drivers
            .iter()
            .map(|row| (row.driver.as_str(), row.measurement.total_tokens))
            .collect();
        assert_eq!(drivers, [("codex", 500), ("claude", 300)]);
        assert_eq!(filed.measurement.total_tokens, 800);

        let stage_sum: i64 = report.stages.iter().map(|row| row.measurement.total_tokens).sum();
        assert_eq!(stage_sum, report.overall.total_tokens);
        assert_eq!(report.overall.total_tokens, 900);
    }

    #[test]
    fn a_window_larger_than_the_listing_cap_has_complete_totals_in_both_reports() {
        let over_cap = DEFAULT_RUN_CAP as usize + 1;
        let runs: Vec<UsageRunRecord> = (0..over_cap)
            .map(|i| run(&format!("r{i}"), "t_filed", "codex", Some(10)))
            .collect();
        let records = records(runs, vec![task("t_filed", None)]);

        let breakdown = build(&records);
        let rows = build_usage_rows_report(&query(), &records, None);

        assert!(rows.truncated, "the rows path caps only the listing");
        assert_eq!(rows.runs_matched as usize, over_cap);
        assert_eq!(rows.runs_listed, DEFAULT_RUN_CAP);
        assert!(!breakdown.truncated, "the breakdown applies no cap");
        assert_eq!(breakdown.overall.runs_total as usize, over_cap);
        assert_eq!(breakdown.overall.total_tokens, over_cap as i64 * 10);
        assert_eq!(breakdown.overall, rows.overall);
    }

    #[test]
    fn under_the_cap_the_breakdown_total_matches_the_rows_total() {
        let records = records(
            vec![
                run("r1", "t_filed", "claude", Some(40)),
                run("r2", "t_filed", "grok", Some(60)),
                run("r3", "t_filed", "claude", None),
            ],
            vec![task("t_filed", None)],
        );
        let breakdown = build(&records);
        let rows = build_usage_rows_report(&query(), &records, None);
        assert_eq!(breakdown.overall, rows.overall);
        assert_eq!(breakdown.coverage, rows.coverage);
    }

    #[test]
    fn unmeasured_runs_are_counted_in_coverage_and_never_read_as_zero_tokens() {
        let report = build(&records(
            vec![
                run("r1", "t_filed", "claude", Some(100)),
                run("r2", "t_filed", "claude", None),
            ],
            vec![task("t_filed", None)],
        ));
        let filed = stage(&report, "filed_work");
        assert_eq!(filed.measurement.total_tokens, 100);
        assert_eq!(filed.measurement.runs_unmeasured, 1);
        assert_eq!(filed.measurement.runs_zero, 0);
        assert_eq!(report.coverage.runs_unmeasured, 1);
    }

    #[test]
    fn credit_billed_runs_are_left_out_of_token_totals_and_reported_in_coverage() {
        let mut kiro = run("r_kiro", "t_filed", "kiro", None);
        kiro.usage_unavailable = Some(crate::classify::DEFAULT_NO_TOKEN_USAGE_REASON.to_owned());
        let report = build(&records(
            vec![run("r1", "t_filed", "claude", Some(100)), kiro],
            vec![task("t_filed", None)],
        ));
        let filed = stage(&report, "filed_work");
        assert_eq!(filed.measurement.total_tokens, 100);
        assert_eq!(report.coverage.runs_excluded_credit_billed, 1);
        assert_eq!(report.coverage.runs_unmeasured, 0, "credit-billed is not unmeasured");
    }

    fn bucket<'a>(report: &'a TokenUsageStageBreakdownReport, id: &str) -> &'a boss_protocol::UsageStageBucketRow {
        report
            .buckets
            .iter()
            .find(|row| row.bucket == id)
            .unwrap_or_else(|| panic!("no {id} bucket in {:?}", report.buckets))
    }

    #[test]
    fn buckets_fold_their_stages_and_carry_engine_shares() {
        let report = build(&records(
            vec![
                run("r1", "t_filed", "claude", Some(300)),
                run("r2", "t_filed", "codex", Some(500)),
                run("r3", "t_conflict", "codex", Some(200)),
            ],
            vec![
                task("t_filed", None),
                task("t_conflict", Some(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}c1"))),
            ],
        ));

        let ids: Vec<&str> = report.buckets.iter().map(|row| row.bucket.as_str()).collect();
        assert_eq!(ids, ["implementation", "revisions"]);
        let implementation = bucket(&report, "implementation");
        assert_eq!(implementation.stages, ["filed_work"]);
        assert_eq!(implementation.measurement.total_tokens, 800);
        assert_eq!(implementation.share_of_total_tokens, Some(0.8));
        assert_eq!(bucket(&report, "revisions").share_of_total_tokens, Some(0.2));

        let filed = stage(&report, "filed_work");
        assert_eq!(filed.share_of_total_tokens, Some(0.8));
        let driver_shares: Vec<Option<f64>> = filed.drivers.iter().map(|row| row.share_of_stage_tokens).collect();
        assert_eq!(driver_shares, [Some(0.625), Some(0.375)]);
    }

    #[test]
    fn a_missing_token_class_stays_a_floor_in_the_bucket() {
        let mut partial = run("r1", "t_filed", "claude", Some(100));
        partial.cache_read_tokens = None;
        let report = build(&records(vec![partial], vec![task("t_filed", None)]));
        let implementation = bucket(&report, "implementation");
        assert!(implementation.measurement.tokens_partial);
        assert_eq!(implementation.measurement.cache_read_tokens, None);
    }

    #[test]
    fn unmeasured_and_credit_billed_only_aggregates_have_no_shares() {
        let mut kiro = run("r_kiro", "t_filed", "kiro", None);
        kiro.usage_unavailable = Some(crate::classify::DEFAULT_NO_TOKEN_USAGE_REASON.to_owned());
        for runs in [vec![run("r1", "t_filed", "claude", None)], vec![kiro]] {
            let report = build(&records(runs, vec![task("t_filed", None)]));
            let implementation = bucket(&report, "implementation");
            assert_eq!(implementation.measurement.runs_measured, 0);
            assert_eq!(implementation.share_of_total_tokens, None);
            assert_eq!(stage(&report, "filed_work").share_of_total_tokens, None);
            assert_eq!(stage(&report, "filed_work").drivers[0].share_of_stage_tokens, None);
        }
    }

    #[test]
    fn a_measured_zero_has_a_zero_share_beside_spend_elsewhere() {
        let report = build(&records(
            vec![
                run("r1", "t_filed", "claude", Some(0)),
                run("r2", "t_conflict", "codex", Some(10)),
            ],
            vec![
                task("t_filed", None),
                task("t_conflict", Some(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}c1"))),
            ],
        ));
        assert_eq!(bucket(&report, "implementation").share_of_total_tokens, Some(0.0));
        assert_eq!(bucket(&report, "implementation").measurement.runs_zero, 1);
    }
}
