//! Execution-first-start experiment cohorts. PR publication, family enrollment
//! exclusions and the family's first driver do not select these samples.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_protocol::{
    DriverSource, DurationStatistic, ExecutionDurationGroup, ExecutionGuardrailCounts, ExecutionGuardrailStats,
    ExperimentDurationDelta, ExperimentExecutionGroup, ExperimentExecutionOutcomes, MeasuredDurationFamilies,
    duration_statistics,
};
use boss_usage_report::{UsageRowsQuery, UsageWindowRecords};

use crate::outcomes::MIN_COMPARABLE_FAMILIES_PER_ARM;

/// Match the existing cost comparison's tolerance for missing measurements.
const MAX_UNMEASURED_SHARE: f64 = 0.05;
type CellKey = (String, u8, String, String, String);
type DriverCellKey = (String, u8, String, String);

#[derive(Default)]
struct Evidence {
    families: BTreeMap<&'static str, BTreeSet<String>>,
    guardrails: ExecutionGuardrailStats,
}

fn cell_key(group: &ExecutionDurationGroup) -> CellKey {
    (
        group.driver.clone(),
        driver_source_rank(group.driver_source),
        group.pipeline_stage.clone(),
        group.execution_kind.clone(),
        group.experiment_arm.clone(),
    )
}

fn driver_source_rank(source: DriverSource) -> u8 {
    match source {
        DriverSource::LaunchTuple => 0,
        DriverSource::Resolved => 1,
        DriverSource::Unknown => 2,
    }
}

fn add_counts(total: &mut ExecutionGuardrailCounts, counts: &ExecutionGuardrailCounts) {
    total.cleanup_failures += counts.cleanup_failures;
    total.executions_reaped += counts.executions_reaped;
    total.executions_wait_expired += counts.executions_wait_expired;
    total.stale_reaps += counts.stale_reaps;
    total.waits_declared += counts.waits_declared;
    total.waits_expired += counts.waits_expired;
}

fn ratio(numerator: u64, denominator: u64) -> Option<f64> {
    (denominator > 0).then(|| numerator as f64 / denominator as f64)
}

/// Reuse the rows report's classification and distributions, with metric-specific
/// distinct-family evidence and durable operational counts. The time window
/// selects executions by first start; all recovered runs and later events of
/// those executions contribute through the observation time.
pub fn build_experiment_execution_outcomes(
    query: &UsageRowsQuery,
    records: &UsageWindowRecords,
    guardrails_since: Option<i64>,
    events: &HashMap<String, ExecutionGuardrailCounts>,
) -> ExperimentExecutionOutcomes {
    let mut evidence: BTreeMap<CellKey, Evidence> = BTreeMap::new();
    let mut report =
        boss_usage_report::duration::build_execution_duration_report_observing(query, records, false, |sample| {
            let execution = sample.execution;
            let key = (
                sample.driver.to_owned(),
                driver_source_rank(sample.driver_source),
                sample.pipeline_stage.to_owned(),
                execution.execution_kind.clone(),
                sample.experiment_arm.to_owned(),
            );
            let cell = evidence.entry(key).or_default();
            for (metric, measured) in sample.measured {
                if measured && let Some(task) = sample.task {
                    cell.families
                        .entry(metric.as_str())
                        .or_default()
                        .insert(task.chain_root_id.clone());
                }
            }
            let counts = events.get(&execution.execution_id).cloned().unwrap_or_default();
            add_counts(&mut cell.guardrails.observed, &counts);
            if let Some(start) = execution.execution_started_at_epoch_s {
                if guardrails_since.is_some_and(|since| start >= since && start <= query.generated_at_epoch_s) {
                    cell.guardrails.instrumented_executions += 1;
                    cell.guardrails.ongoing_instrumented_executions += u64::from(sample.censored);
                    add_counts(&mut cell.guardrails.covered, &counts);
                } else {
                    cell.guardrails.uninstrumented_executions += 1;
                }
            }
        });
    let groups: Vec<_> = report
        .groups
        .drain(..)
        .map(|duration| {
            let mut evidence = evidence.remove(&cell_key(&duration)).unwrap_or_default();
            let stats = &mut evidence.guardrails;
            stats.stale_reap_rate = ratio(stats.covered.executions_reaped, stats.instrumented_executions);
            stats.wait_expired_execution_rate =
                ratio(stats.covered.executions_wait_expired, stats.instrumented_executions);
            stats.wait_expiry_rate = ratio(stats.covered.waits_expired, stats.covered.waits_declared);
            let measured_families = duration_statistics(&duration)
                .map(|stat| MeasuredDurationFamilies {
                    families: evidence
                        .families
                        .get(stat.metric.as_str())
                        .map_or(0, |roots| roots.len() as u64),
                    metric: stat.metric,
                })
                .collect();
            ExperimentExecutionGroup {
                duration,
                guardrails: evidence.guardrails,
                measured_families,
            }
        })
        .collect();
    let comparisons = comparisons(&groups);
    ExperimentExecutionOutcomes::builder()
        .basis("execution_first_start/actual_execution_driver")
        .version(1)
        .comparisons(comparisons)
        .groups(groups)
        .max_unmeasured_share(MAX_UNMEASURED_SHARE)
        .min_measured_families(MIN_COMPARABLE_FAMILIES_PER_ARM)
        .report(report)
        .maybe_guardrails_since_epoch_s(guardrails_since)
        .build()
}

fn measured_families(group: Option<&ExperimentExecutionGroup>, stat: &DurationStatistic) -> u64 {
    group
        .and_then(|g| g.measured_families.iter().find(|count| count.metric == stat.metric))
        .map_or(0, |count| count.families)
}

fn shortfall(arm: &str, stat: Option<&DurationStatistic>, families: u64) -> Option<String> {
    let Some(stat) = stat else {
        return Some(format!("{arm} has no executions"));
    };
    if families < MIN_COMPARABLE_FAMILIES_PER_ARM {
        return Some(format!(
            "{arm} has {families} measured families; need {MIN_COMPARABLE_FAMILIES_PER_ARM}"
        ));
    }
    let c = &stat.coverage;
    let started = u64::from(c.eligible) + u64::from(c.censored);
    let missing_share = ratio(started.saturating_sub(u64::from(c.measured)), started);
    if missing_share.is_none_or(|share| share > MAX_UNMEASURED_SHARE) {
        return Some(format!(
            "{arm} has {} measured / {started} started executions ({} ongoing); need at least 95% coverage",
            c.measured, c.censored
        ));
    }
    None
}

fn comparisons(groups: &[ExperimentExecutionGroup]) -> Vec<ExperimentDurationDelta> {
    let mut pairs: BTreeMap<DriverCellKey, [Option<&ExperimentExecutionGroup>; 2]> = BTreeMap::new();
    for group in groups {
        let slot = match group.duration.experiment_arm.as_str() {
            "treatment" => 0,
            "control" => 1,
            _ => continue,
        };
        let (driver, source, stage, kind, _) = cell_key(&group.duration);
        pairs.entry((driver, source, stage, kind)).or_default()[slot] = Some(group);
    }
    let mut result = Vec::new();
    for ((driver, source, stage, kind), [treatment, control]) in pairs {
        let template = treatment.or(control).expect("cell has at least one arm");
        for stat in template.statistics() {
            let t = treatment.and_then(|g| g.statistics().find(|s| s.metric == stat.metric));
            let c = control.and_then(|g| g.statistics().find(|s| s.metric == stat.metric));
            let tf = measured_families(treatment, stat);
            let cf = measured_families(control, stat);
            let reason = if source != 0 {
                Some("execution launch driver was not recorded".to_owned())
            } else {
                let reasons: Vec<_> = [shortfall("treatment", t, tf), shortfall("control", c, cf)]
                    .into_iter()
                    .flatten()
                    .collect();
                (!reasons.is_empty()).then(|| reasons.join("; "))
            };
            let delta = |field: fn(&DurationStatistic) -> Option<f64>| -> Option<f64> {
                if reason.is_some() {
                    return None;
                }
                Some(field(t?)? - field(c?)?)
            };
            let median = delta(|s| s.median_ms);
            let relative = median
                .zip(c.and_then(|s| s.median_ms))
                .and_then(|(d, base)| (base > 0.0).then_some(d / base));
            result.push(
                ExperimentDurationDelta::builder()
                    .driver(&driver)
                    .execution_kind(&kind)
                    .pipeline_stage(&stage)
                    .metric(stat.metric)
                    .control_measured_families(cf)
                    .treatment_measured_families(tf)
                    .maybe_mean_ms(delta(|s| s.mean_ms))
                    .maybe_median_ms(median)
                    .maybe_p90_ms(delta(|s| s.p90_ms))
                    .maybe_median_relative_change(relative)
                    .maybe_not_comparable_reason(reason)
                    .build(),
            );
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::DurationMetric;
    use boss_usage_report::{RecordedDriver, UsageDurationExecutionRecord, UsageDurationRunRecord, UsageTaskRecord};

    fn query() -> UsageRowsQuery {
        UsageRowsQuery::builder()
            .experiment("alpha")
            .since_epoch_s(100)
            .until_epoch_s(200)
            .generated_at_epoch_s(1000)
            .capture_start_epoch_s(0)
            .retention_max_age_secs(1000)
            .build()
    }

    fn cohort() -> UsageWindowRecords {
        let mut records = UsageWindowRecords::default();
        for (arm, seconds) in [("treatment", 50), ("control", 40)] {
            for i in 0..20 {
                let id = format!("{arm}-{i}");
                records.tasks.push(
                    UsageTaskRecord::builder()
                        .task_id(&id)
                        .name(&id)
                        .kind("task")
                        .status("done")
                        .product_id("product")
                        .chain_root_id(&id)
                        .run_count_all_time(1)
                        .build(),
                );
                records.duration_executions.push(
                    UsageDurationExecutionRecord::builder()
                        .execution_id(&id)
                        .work_item_id(&id)
                        .execution_kind("task_implementation")
                        .execution_status("completed")
                        .execution_created_at_epoch_s(90)
                        .execution_started_at_epoch_s(100)
                        .execution_finished_at_epoch_s(100 + seconds)
                        .driver(RecordedDriver::LaunchTuple("claude".into()))
                        .experiment_arms(format!(r#"{{"alpha":"{arm}"}}"#))
                        .build(),
                );
                records.duration_runs.push(
                    UsageDurationRunRecord::builder()
                        .execution_id(&id)
                        .run_id(&id)
                        .agent_active_ms(5000)
                        .active_time_complete(true)
                        .build(),
                );
            }
        }
        records
    }

    fn report(records: &UsageWindowRecords) -> ExperimentExecutionOutcomes {
        build_experiment_execution_outcomes(&query(), records, Some(100), &HashMap::new())
    }

    fn wall_delta(report: &ExperimentExecutionOutcomes) -> &ExperimentDurationDelta {
        report
            .comparisons
            .iter()
            .find(|d| d.metric == DurationMetric::RawWall)
            .unwrap()
    }

    #[test]
    fn duration_delta_is_per_execution_with_distinct_measured_family_gate() {
        let mut records = cohort();
        let r = report(&records);
        let d = wall_delta(&r);
        assert_eq!(
            (d.median_ms, d.p90_ms, d.median_relative_change),
            (Some(10_000.0), Some(10_000.0), Some(0.25))
        );
        // Many recovered runs do not turn one execution into multiple samples.
        records.duration_runs.push(records.duration_runs[0].clone());
        assert_eq!(wall_delta(&report(&records)), d);
        // Nor do repeated executions of one PR family satisfy a family gate.
        for task in &mut records.tasks {
            task.chain_root_id = "one-family".into();
        }
        let r = report(&records);
        let d = wall_delta(&r);
        assert_eq!(d.treatment_measured_families, 1);
        assert!(d.median_ms.is_none());
        assert!(
            d.not_comparable_reason
                .as_deref()
                .unwrap()
                .contains("1 measured families")
        );
    }

    #[test]
    fn missing_and_ongoing_samples_withhold_deltas_without_becoming_zero() {
        let mut records = cohort();
        records.duration_executions[0].execution_finished_at_epoch_s = None;
        records.duration_executions[1].execution_status = "running".into();
        records.duration_executions[1].execution_finished_at_epoch_s = None;
        let r = report(&records);
        let t = r
            .groups
            .iter()
            .find(|g| g.duration.experiment_arm == "treatment")
            .unwrap();
        assert_eq!(t.duration.wall.median_ms, Some(50_000.0));
        assert_eq!(
            (
                t.duration.wall.coverage.measured,
                t.duration.wall.coverage.missing,
                t.duration.wall.coverage.censored
            ),
            (18, 1, 1)
        );
        assert!(
            wall_delta(&r)
                .not_comparable_reason
                .as_deref()
                .unwrap()
                .contains("18 measured / 20 started")
        );
        // Active coverage is evaluated separately from wall coverage.
        records = cohort();
        records.duration_runs[0].active_time_complete = None;
        records.duration_runs[1].agent_active_ms = None;
        let r = report(&records);
        assert!(wall_delta(&r).not_comparable_reason.is_none());
        let active = r
            .comparisons
            .iter()
            .find(|d| d.metric == DurationMetric::CompleteActive)
            .unwrap();
        assert!(active.not_comparable_reason.is_some());
        assert!(active.median_ms.is_none());
    }

    #[test]
    fn driver_stage_kind_and_arm_cells_are_independent_of_family_first_driver() {
        let mut records = cohort();
        records.duration_executions[0].driver = RecordedDriver::LaunchTuple("codex".into());
        records.duration_executions[0].execution_kind = "pr_review".into();
        records.duration_executions[0].review_member_role = Some("reviewer".into());
        records.duration_executions[1].driver = RecordedDriver::Resolved("codex".into());
        records.duration_executions[2].experiment_arms = Some(r#"{"alpha":"stopped"}"#.into());
        records.duration_executions[3].experiment_arms = None;
        let r = report(&records);
        let codex = r.groups.iter().find(|g| g.duration.driver == "codex").unwrap();
        assert_eq!(codex.duration.wall.coverage.measured, 1);
        assert_eq!(codex.duration.execution_kind, "pr_review");
        assert_ne!(codex.duration.pipeline_stage, "filed_work");
        assert!(
            r.groups
                .iter()
                .any(|g| g.duration.driver_source == DriverSource::Resolved)
        );
        assert_eq!(r.report.wall.coverage.measured, 40);
        assert!(
            r.comparisons
                .iter()
                .filter(|d| d.driver == "codex")
                .all(|d| d.not_comparable_reason.is_some())
        );
        // Window is based on first start, not creation, finish or recovered run.
        records.duration_executions[0].execution_started_at_epoch_s = Some(99);
        assert_eq!(report(&records).report.wall.coverage.measured, 39);
    }

    #[test]
    fn old_instrumentation_is_unknown_and_ongoing_executions_enter_event_denominators() {
        let mut records = cohort();
        records.duration_executions[0].execution_started_at_epoch_s = Some(99);
        records.duration_executions[1].execution_status = "running".into();
        records.duration_executions[1].execution_finished_at_epoch_s = None;
        let mut q = query();
        q.since_epoch_s = 0;
        let events = HashMap::from([(
            "treatment-1".into(),
            ExecutionGuardrailCounts {
                waits_declared: 3,
                waits_expired: 2,
                executions_wait_expired: 1,
                ..Default::default()
            },
        )]);
        let r = build_experiment_execution_outcomes(&q, &records, Some(100), &events);
        let g = &r
            .groups
            .iter()
            .find(|g| g.duration.experiment_arm == "treatment")
            .unwrap()
            .guardrails;
        assert_eq!(
            (
                g.instrumented_executions,
                g.uninstrumented_executions,
                g.ongoing_instrumented_executions
            ),
            (19, 1, 1)
        );
        assert_eq!(g.wait_expiry_rate, Some(2.0 / 3.0));
        assert_eq!(g.wait_expired_execution_rate, Some(1.0 / 19.0));
        let old = build_experiment_execution_outcomes(&q, &records, None, &events);
        let g = &old
            .groups
            .iter()
            .find(|g| g.duration.experiment_arm == "treatment")
            .unwrap()
            .guardrails;
        assert_eq!(g.observed.waits_expired, 2);
        assert_eq!(g.covered.waits_expired, 0);
        assert!(g.wait_expiry_rate.is_none());
        assert!(g.stale_reap_rate.is_none());
    }
}
