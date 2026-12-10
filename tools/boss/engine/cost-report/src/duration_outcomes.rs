//! Execution-first-start experiment cohorts.
//!
//! Family eligibility is resolved from the family's complete launch-arm
//! history before any execution sample is built. Only families with one
//! consistent enrolled arm contribute executions, and a registered
//! experiment's affected stage and launch-time run predicate select the
//! execution identities once. Actual driver attribution stays on each
//! execution, independent of the family's first driver.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_engine_storage_values::{Enrolment, FamilyEnrolmentRecord, experiment_enrolment};
use boss_feature_flags::{ExperimentArm, ExperimentArmSet, ExperimentFocus, QualificationSource};
use boss_protocol::{
    DriverSource, DurationStatistic, ExecutionDurationGroup, ExecutionGuardrailCounts, ExecutionGuardrailStats,
    ExperimentCohortExclusion, ExperimentDurationDelta, ExperimentExecutionGroup, ExperimentExecutionOutcomes,
    MeasuredDurationFamilies, UsageNote, duration_statistics,
};
use boss_usage_report::{
    UsageDurationRunRecord, UsageRowsQuery, UsageTaskRecord, UsageWindowRecords, pipeline_stage_of,
};

use crate::outcomes::MIN_COMPARABLE_FAMILIES_PER_ARM;

/// Match the existing cost comparison's tolerance for missing measurements.
const MAX_UNMEASURED_SHARE: f64 = 0.05;
type CellKey = (String, u8, String, String, String);
type DriverCellKey = (String, u8, String, String);

const FAMILY_MIXED: &str = "family_mixed_or_unknown_arm";
const FAMILY_STOPPED: &str = "family_experiment_stopped";
const FAMILY_NOT_APPLICABLE: &str = "family_not_applicable_to_experiment_driver";
const FAMILY_NOT_ELIGIBLE: &str = "family_not_eligible";
const FAMILY_UNSPLIT: &str = "family_unsplit";
const FAMILY_NOT_ENROLLED: &str = "family_not_enrolled";
const FAMILY_NOT_RECORDED: &str = "family_not_recorded";
const STAGE_NOT_AFFECTED: &str = "execution_outside_affected_stage";
const PREDICATE_NOT_MATCHED: &str = "execution_predicate_not_matched";
const PREDICATE_NOT_RECORDED: &str = "execution_predicate_not_recorded";

/// The experiment scope and canonical family evidence a caller must supply
/// before execution samples are built.
#[derive(Debug, Clone, Copy)]
pub struct ExperimentExecutionCohort<'a> {
    pub experiment: &'a str,
    pub focus: Option<ExperimentFocus>,
    pub family_enrolments: &'a [FamilyEnrolmentRecord],
    /// Executions the duration window dropped as outside the affected stage.
    /// Counted here so the SQL load can stay on the selected stage without
    /// losing the named exclusion.
    pub off_stage_executions: u64,
}

#[derive(Default)]
struct Evidence {
    families: BTreeMap<&'static str, BTreeSet<String>>,
    guardrails: ExecutionGuardrailStats,
}

#[derive(Default)]
struct ExclusionTally {
    families: BTreeSet<String>,
    executions: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PredicateMatch {
    Matched,
    NotMatched,
    Unknown,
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

fn record_excluded_execution(
    exclusions: &mut BTreeMap<&'static str, ExclusionTally>,
    reason: &'static str,
    family_root: Option<&str>,
) {
    let tally = exclusions.entry(reason).or_default();
    if let Some(root) = family_root {
        tally.families.insert(root.to_owned());
    }
    tally.executions += 1;
}

/// A family with no selected-window execution row. Execution counts stay
/// the selected-window rows that did not enter a duration group.
fn record_excluded_family(
    exclusions: &mut BTreeMap<&'static str, ExclusionTally>,
    reason: &'static str,
    family_root: &str,
) {
    exclusions
        .entry(reason)
        .or_default()
        .families
        .insert(family_root.to_owned());
}

fn finish_exclusions(
    exclusions: BTreeMap<&'static str, ExclusionTally>,
    selected_families: &BTreeSet<String>,
) -> Vec<ExperimentCohortExclusion> {
    exclusions
        .into_iter()
        .map(|(reason, tally)| {
            // A family with any selected execution is not an excluded family,
            // even when another of its executions failed this check.
            let families = tally.families.difference(selected_families).count() as u64;
            ExperimentCohortExclusion::builder()
                .reason(reason.to_owned())
                .families(families)
                .executions(tally.executions)
                .build()
        })
        .collect()
}

fn enrolled_arm_set(experiment: &str, arm: &str) -> Option<String> {
    let arm = match arm {
        "treatment" => ExperimentArm::Treatment,
        "control" => ExperimentArm::Control,
        _ => return None,
    };
    let mut set = ExperimentArmSet::new();
    set.insert(experiment, arm);
    Some(set.encode())
}

/// An execution matches the predicate when at least one of its launch-time run
/// records matched. Missing evidence is unknown, not a non-match: an execution
/// with only non-matching records is false, while one with no record (or a mix
/// of non-matches and missing records) cannot be classified historically.
fn predicate_match(runs: &[&UsageDurationRunRecord], experiment: &str) -> PredicateMatch {
    let mut saw_non_match = false;
    let mut saw_unknown = false;
    for run in runs {
        match &run.experiment_matches {
            Some(matches) if matches.iter().any(|key| key == experiment) => return PredicateMatch::Matched,
            Some(_) => saw_non_match = true,
            None => saw_unknown = true,
        }
    }
    if saw_unknown || !saw_non_match {
        PredicateMatch::Unknown
    } else {
        PredicateMatch::NotMatched
    }
}

/// Reuse the rows report's classification and distributions, with metric-specific
/// distinct-family evidence and durable operational counts. The time window
/// selects executions by first start; all recovered runs and later events of
/// those executions contribute through the observation time.
///
/// `cohort` supplies the registered experiment focus and every selected
/// family's complete launch history. The selection it drives is applied before
/// the duration report is built, so groups, report-level aggregates, family
/// gates and guardrail denominators all describe the same enrolled cohort.
pub fn build_experiment_execution_outcomes(
    query: &UsageRowsQuery,
    records: &UsageWindowRecords,
    guardrails_since: Option<i64>,
    events: &HashMap<String, ExecutionGuardrailCounts>,
    cohort: ExperimentExecutionCohort<'_>,
) -> ExperimentExecutionOutcomes {
    let tasks: HashMap<&str, &UsageTaskRecord> =
        records.tasks.iter().map(|task| (task.task_id.as_str(), task)).collect();
    let mut runs_by_execution: HashMap<&str, Vec<&UsageDurationRunRecord>> = HashMap::new();
    for run in &records.duration_runs {
        runs_by_execution
            .entry(run.execution_id.as_str())
            .or_default()
            .push(run);
    }
    let applicable_drivers = cohort.focus.and_then(|focus| focus.applicable_drivers.drivers());
    let enrolments: HashMap<&str, Enrolment<'_>> = cohort
        .family_enrolments
        .iter()
        .map(|family| {
            (
                family.family_root.as_str(),
                experiment_enrolment(&family.launch_arms, family.first_driver.as_deref(), applicable_drivers),
            )
        })
        .collect();

    let mut exclusions: BTreeMap<&'static str, ExclusionTally> = BTreeMap::new();
    let mut selected_executions = Vec::new();
    for execution in &records.duration_executions {
        let Some(family_root) = execution.experiment_family_root.as_deref() else {
            record_excluded_execution(&mut exclusions, FAMILY_NOT_RECORDED, None);
            continue;
        };
        let Some(enrolment) = enrolments.get(family_root) else {
            record_excluded_execution(&mut exclusions, FAMILY_NOT_RECORDED, Some(family_root));
            continue;
        };
        let arm = match enrolment {
            Enrolment::Arm(arm) if matches!(*arm, "treatment" | "control") => *arm,
            Enrolment::Arm(_) | Enrolment::Mixed => {
                record_excluded_execution(&mut exclusions, FAMILY_MIXED, Some(family_root));
                continue;
            }
            Enrolment::Stopped => {
                record_excluded_execution(&mut exclusions, FAMILY_STOPPED, Some(family_root));
                continue;
            }
            Enrolment::NotApplicable => {
                record_excluded_execution(&mut exclusions, FAMILY_NOT_APPLICABLE, Some(family_root));
                continue;
            }
            Enrolment::NotEligible => {
                record_excluded_execution(&mut exclusions, FAMILY_NOT_ELIGIBLE, Some(family_root));
                continue;
            }
            Enrolment::Unsplit => {
                record_excluded_execution(&mut exclusions, FAMILY_UNSPLIT, Some(family_root));
                continue;
            }
            Enrolment::NotEnrolled => {
                record_excluded_execution(&mut exclusions, FAMILY_NOT_ENROLLED, Some(family_root));
                continue;
            }
            Enrolment::NotRecorded => {
                record_excluded_execution(&mut exclusions, FAMILY_NOT_RECORDED, Some(family_root));
                continue;
            }
        };
        if let Some(focus) = cohort.focus {
            let task = tasks.get(execution.task_key()).copied();
            let stage = pipeline_stage_of(
                &execution.execution_kind,
                execution.review_member_role.as_deref(),
                task.and_then(|task| task.created_via.as_deref()),
            );
            if stage != focus.primary_stage {
                record_excluded_execution(&mut exclusions, STAGE_NOT_AFFECTED, Some(family_root));
                continue;
            }
            if focus.run_predicate.is_some() {
                let empty = Vec::new();
                let runs = runs_by_execution.get(execution.execution_id.as_str()).unwrap_or(&empty);
                match predicate_match(runs, cohort.experiment) {
                    PredicateMatch::Matched => {}
                    PredicateMatch::NotMatched => {
                        record_excluded_execution(&mut exclusions, PREDICATE_NOT_MATCHED, Some(family_root));
                        continue;
                    }
                    PredicateMatch::Unknown => {
                        record_excluded_execution(&mut exclusions, PREDICATE_NOT_RECORDED, Some(family_root));
                        continue;
                    }
                }
            }
        }
        let mut execution = execution.clone();
        // Family enrollment, not this execution's own arm-set field, decides
        // the comparison arm. This keeps post-merge executions and recovered
        // rows from splitting an otherwise arm-consistent family.
        execution.experiment_arms = enrolled_arm_set(cohort.experiment, arm);
        selected_executions.push(execution);
    }
    let selected_ids: BTreeSet<String> = selected_executions
        .iter()
        .map(|execution| execution.execution_id.clone())
        .collect();
    let selected_families: BTreeSet<String> = selected_executions
        .iter()
        .filter_map(|execution| execution.experiment_family_root.clone())
        .collect();
    let already_excluded: BTreeSet<String> = exclusions
        .values()
        .flat_map(|tally| tally.families.iter().cloned())
        .collect();
    for (root, enrolment) in &enrolments {
        if selected_families.contains(*root) || already_excluded.contains(*root) {
            continue;
        }
        let reason = match enrolment {
            Enrolment::Arm(_) => continue,
            Enrolment::Mixed => FAMILY_MIXED,
            Enrolment::Stopped => FAMILY_STOPPED,
            Enrolment::NotApplicable => FAMILY_NOT_APPLICABLE,
            Enrolment::NotEligible => FAMILY_NOT_ELIGIBLE,
            Enrolment::Unsplit => FAMILY_UNSPLIT,
            Enrolment::NotEnrolled => FAMILY_NOT_ENROLLED,
            Enrolment::NotRecorded => FAMILY_NOT_RECORDED,
        };
        record_excluded_family(&mut exclusions, reason, root);
    }
    if cohort.off_stage_executions > 0 {
        exclusions.entry(STAGE_NOT_AFFECTED).or_default().executions += cohort.off_stage_executions;
    }
    let mut selected_records = records.clone();
    selected_records.duration_executions = selected_executions;
    selected_records
        .duration_runs
        .retain(|run| selected_ids.contains(run.execution_id.as_str()));
    let mut duration_query = query.clone();
    duration_query.experiment = Some(cohort.experiment.to_owned());

    let mut evidence: BTreeMap<CellKey, Evidence> = BTreeMap::new();
    let mut report = boss_usage_report::duration::build_execution_duration_report_observing(
        &duration_query,
        &selected_records,
        false,
        |sample| {
            let execution = sample.execution;
            let key = (
                sample.driver.to_owned(),
                driver_source_rank(sample.driver_source),
                sample.pipeline_stage.to_owned(),
                execution.execution_kind.clone(),
                sample.experiment_arm.to_owned(),
            );
            let cell = evidence.entry(key).or_default();
            if let Some(family_root) = execution
                .experiment_family_root
                .as_deref()
                .or_else(|| sample.task.map(|task| task.chain_root_id.as_str()))
            {
                for (metric, measured) in sample.measured {
                    if measured {
                        cell.families
                            .entry(metric.as_str())
                            .or_default()
                            .insert(family_root.to_owned());
                    }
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
        },
    );
    if let Some(tally) = exclusions.get(PREDICATE_NOT_RECORDED) {
        let since = QualificationSource::ExperimentMatches
            .recorded_since_utc()
            .unwrap_or("unknown");
        report.notes.push(UsageNote {
            code: PREDICATE_NOT_RECORDED.to_owned(),
            detail: format!(
                "{} execution(s) across {} family(ies) in the affected stage had no launch-time predicate-match record and were excluded, not counted as non-matches. Predicate recording began {since}.",
                tally.executions,
                tally.families.len()
            ),
        });
    }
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
        .basis("execution_first_start/family_enrolled_affected_stage/actual_execution_driver")
        .version(1)
        .comparisons(comparisons)
        .groups(groups)
        .max_unmeasured_share(MAX_UNMEASURED_SHARE)
        .min_measured_families(MIN_COMPARABLE_FAMILIES_PER_ARM)
        .report(report)
        .exclusions(finish_exclusions(exclusions, &selected_families))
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
        let required_coverage = 100.0 * (1.0 - MAX_UNMEASURED_SHARE);
        return Some(format!(
            "{arm} has {} measured / {started} started executions ({} ongoing); need at least {required_coverage:.0}% coverage",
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
    use boss_engine_storage_values::RecordedLaunchArm;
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
                        .experiment_family_root(&id)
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

    fn family_enrolments(records: &UsageWindowRecords) -> Vec<FamilyEnrolmentRecord> {
        let mut families: BTreeMap<String, (Option<String>, Vec<RecordedLaunchArm>)> = BTreeMap::new();
        for execution in &records.duration_executions {
            let root = execution
                .experiment_family_root
                .clone()
                .unwrap_or_else(|| execution.task_key().to_owned());
            let arm = match execution.experiment_arms.as_deref() {
                None => RecordedLaunchArm::NotRecorded,
                Some(text) => match ExperimentArmSet::decode(text) {
                    Ok(set) => match set.get("alpha") {
                        Some(arm) => RecordedLaunchArm::Arm(arm.as_str().to_owned()),
                        None => RecordedLaunchArm::NotEnrolled,
                    },
                    Err(_) => RecordedLaunchArm::NotRecorded,
                },
            };
            let entry = families
                .entry(root)
                .or_insert_with(|| (execution.driver.slug().map(str::to_owned), Vec::new()));
            entry.1.push(arm);
        }
        families
            .into_iter()
            .map(|(family_root, (first_driver, launch_arms))| FamilyEnrolmentRecord {
                family_root,
                first_driver,
                launch_arms,
            })
            .collect()
    }

    fn report_with_cohort(
        records: &UsageWindowRecords,
        cohort: ExperimentExecutionCohort<'_>,
    ) -> ExperimentExecutionOutcomes {
        build_experiment_execution_outcomes(&query(), records, Some(100), &HashMap::new(), cohort)
    }

    fn report(records: &UsageWindowRecords) -> ExperimentExecutionOutcomes {
        let family_enrolments = family_enrolments(records);
        report_with_cohort(
            records,
            ExperimentExecutionCohort {
                experiment: "alpha",
                focus: None,
                family_enrolments: &family_enrolments,
                off_stage_executions: 0,
            },
        )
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
        for execution in &mut records.duration_executions {
            execution.experiment_family_root = Some(
                if execution.experiment_arms.as_deref() == Some(r#"{"alpha":"treatment"}"#) {
                    "one-treatment-family".into()
                } else {
                    "one-control-family".into()
                },
            );
        }
        let r = report(&records);
        let d = wall_delta(&r);
        assert_eq!(d.treatment_measured_families, 1);
        assert_eq!(d.control_measured_families, 1);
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
        let reason = wall_delta(&r).not_comparable_reason.as_deref().unwrap();
        assert!(reason.contains("18 measured / 20 started"), "{reason}");
        assert!(
            reason.contains(&format!(
                "need at least {:.0}% coverage",
                100.0 * (1.0 - MAX_UNMEASURED_SHARE)
            )),
            "{reason}"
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
        assert_eq!(r.report.wall.coverage.measured, 38);
        assert!(
            r.comparisons
                .iter()
                .filter(|d| d.driver == "codex")
                .all(|d| d.not_comparable_reason.is_some())
        );
        let exclusions: BTreeMap<_, _> = r
            .exclusions
            .iter()
            .map(|exclusion| (exclusion.reason.as_str(), (exclusion.families, exclusion.executions)))
            .collect();
        assert_eq!(exclusions[FAMILY_STOPPED], (1, 1));
        assert_eq!(exclusions[FAMILY_NOT_RECORDED], (1, 1));
        // Window is based on first start, not creation, finish or recovered run.
        records.duration_executions[0].execution_started_at_epoch_s = Some(99);
        assert_eq!(report(&records).report.wall.coverage.measured, 37);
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
        let family_enrolments = family_enrolments(&records);
        let cohort = ExperimentExecutionCohort {
            experiment: "alpha",
            focus: None,
            family_enrolments: &family_enrolments,
            off_stage_executions: 0,
        };
        let r = build_experiment_execution_outcomes(&q, &records, Some(100), &events, cohort);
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
        let old = build_experiment_execution_outcomes(&q, &records, None, &events, cohort);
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

    fn push_execution(records: &mut UsageWindowRecords, id: &str, family: &str, arms: &str, kind: &str, seconds: i64) {
        records.tasks.push(
            UsageTaskRecord::builder()
                .task_id(id)
                .name(id)
                .kind("task")
                .status("done")
                .product_id("product")
                .chain_root_id(family)
                .run_count_all_time(1)
                .build(),
        );
        records.duration_executions.push(
            UsageDurationExecutionRecord::builder()
                .execution_id(id)
                .work_item_id(id)
                .execution_kind(kind)
                .execution_status("completed")
                .execution_created_at_epoch_s(90)
                .execution_started_at_epoch_s(100)
                .execution_finished_at_epoch_s(100 + seconds)
                .driver(RecordedDriver::LaunchTuple("claude".into()))
                .experiment_arms(arms)
                .experiment_family_root(family)
                .build(),
        );
        records.duration_runs.push(
            UsageDurationRunRecord::builder()
                .execution_id(id)
                .run_id(id)
                .agent_active_ms(5000)
                .active_time_complete(true)
                .build(),
        );
    }

    fn exclusion_counts(report: &ExperimentExecutionOutcomes) -> BTreeMap<&str, (u64, u64)> {
        report
            .exclusions
            .iter()
            .map(|exclusion| (exclusion.reason.as_str(), (exclusion.families, exclusion.executions)))
            .collect()
    }

    #[test]
    fn mixed_arm_families_never_satisfy_the_family_gates() {
        // 20 families each ran a treatment and a control execution in the same
        // driver/stage/kind cell. Grouping by each execution's own arm would give
        // both arms 20 measured families and a delta; family arm-consistency
        // excludes every one of them.
        let mut records = UsageWindowRecords::default();
        for i in 0..20 {
            let family = format!("family-{i}");
            push_execution(
                &mut records,
                &format!("{family}-t"),
                &family,
                r#"{"alpha":"treatment"}"#,
                "task_implementation",
                50,
            );
            push_execution(
                &mut records,
                &format!("{family}-c"),
                &family,
                r#"{"alpha":"control"}"#,
                "task_implementation",
                40,
            );
        }
        let r = report(&records);
        assert!(r.groups.is_empty());
        assert!(r.comparisons.is_empty());
        assert_eq!(r.report.wall.coverage.measured, 0);
        assert_eq!(exclusion_counts(&r)[FAMILY_MIXED], (20, 40));
    }

    #[test]
    fn stopped_families_do_not_count_toward_measured_family_gates() {
        let mut records = cohort();
        let stop = |records: &mut UsageWindowRecords, count: usize| {
            for execution in records.duration_executions.iter_mut().take(count) {
                execution.experiment_arms = Some(r#"{"alpha":"stopped"}"#.into());
            }
        };
        stop(&mut records, 5);
        let r = report(&records);
        let d = wall_delta(&r);
        assert_eq!((d.treatment_measured_families, d.control_measured_families), (15, 20));
        assert!(d.not_comparable_reason.is_none());
        assert_eq!(exclusion_counts(&r)[FAMILY_STOPPED], (5, 5));
        // One more stopped family leaves 14 enrolled families, below the gate,
        // even though every remaining execution is measured.
        stop(&mut records, 6);
        let r = report(&records);
        let d = wall_delta(&r);
        assert_eq!(d.treatment_measured_families, 14);
        assert!(d.median_ms.is_none());
        assert!(
            d.not_comparable_reason
                .as_deref()
                .unwrap()
                .contains("14 measured families")
        );
    }

    #[test]
    fn a_family_enrolled_by_launches_outside_the_window_is_judged_on_all_its_launches() {
        // The window holds only the family's treatment execution, but an earlier
        // launch (outside the window) recorded control.
        let mut records = UsageWindowRecords::default();
        let mut enrolments = Vec::new();
        for i in 0..20 {
            let family = format!("family-{i}");
            push_execution(
                &mut records,
                &family,
                &family,
                r#"{"alpha":"treatment"}"#,
                "task_implementation",
                50,
            );
            enrolments.push(FamilyEnrolmentRecord {
                family_root: family,
                first_driver: Some("claude".into()),
                launch_arms: vec![
                    RecordedLaunchArm::Arm("control".into()),
                    RecordedLaunchArm::Arm("treatment".into()),
                ],
            });
        }
        let r = report_with_cohort(
            &records,
            ExperimentExecutionCohort {
                experiment: "alpha",
                focus: None,
                family_enrolments: &enrolments,
                off_stage_executions: 0,
            },
        );
        assert!(r.groups.is_empty());
        assert_eq!(exclusion_counts(&r)[FAMILY_MIXED], (20, 20));
    }

    #[test]
    fn not_enrolled_executions_stay_out_of_groups_and_report_aggregates() {
        let mut records = cohort();
        for i in 0..5 {
            let id = format!("other-{i}");
            push_execution(
                &mut records,
                &id,
                &id,
                r#"{"beta":"treatment"}"#,
                "task_implementation",
                3600,
            );
        }
        let r = report(&records);
        assert_eq!(r.report.wall.coverage.measured, 40);
        assert_eq!(r.groups.len(), 2);
        assert_eq!(exclusion_counts(&r)[FAMILY_NOT_ENROLLED], (5, 5));
        assert!(r.report.censored_age.median_ms.is_none());
    }

    #[test]
    fn registered_stage_and_launch_predicate_select_the_cohort() {
        let focus = ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::ExperimentMatches,
            primary_stage: pipeline_stage_of("ci_remediation", None, None),
            applicable_drivers: boss_feature_flags::ApplicableDrivers::All,
            run_predicate: Some(boss_feature_flags::ExperimentRunPredicate::CiFixStandardReasoning),
        };
        let mut records = UsageWindowRecords::default();
        for (arm, seconds) in [("treatment", 50), ("control", 40)] {
            for i in 0..20 {
                let id = format!("{arm}-{i}");
                let arms = format!(r#"{{"alpha":"{arm}"}}"#);
                push_execution(&mut records, &id, &id, &arms, "ci_remediation", seconds);
                // Five families per arm did not match the predicate at launch and
                // five have no launch-time evidence.
                records.duration_runs.last_mut().unwrap().experiment_matches = match i {
                    0..5 => Some(Vec::new()),
                    5..10 => None,
                    _ => Some(vec!["alpha".into()]),
                };
            }
            // A different stage in an enrolled matching family is outside the
            // experiment: the family stays selected, the review execution does not.
            let id = format!("{arm}-review");
            push_execution(
                &mut records,
                &id,
                &format!("{arm}-10"),
                &format!(r#"{{"alpha":"{arm}"}}"#),
                "pr_review",
                9_000,
            );
        }
        let family_enrolments = family_enrolments(&records);
        let r = report_with_cohort(
            &records,
            ExperimentExecutionCohort {
                experiment: "alpha",
                focus: Some(focus),
                family_enrolments: &family_enrolments,
                off_stage_executions: 0,
            },
        );
        assert_eq!(r.groups.len(), 2);
        let d = wall_delta(&r);
        assert_eq!((d.treatment_measured_families, d.control_measured_families), (10, 10));
        assert!(
            d.not_comparable_reason.is_some(),
            "10 matching families is below the gate"
        );
        assert_eq!(r.report.wall.coverage.measured, 20);
        let exclusions = exclusion_counts(&r);
        assert_eq!(exclusions[PREDICATE_NOT_MATCHED], (10, 10));
        assert_eq!(exclusions[PREDICATE_NOT_RECORDED], (10, 10));
        // Review executions live on `{arm}-10`, which already has a matching
        // CI-fix execution, so they add executions but not excluded families.
        assert_eq!(exclusions[STAGE_NOT_AFFECTED], (0, 2));
        assert!(r.report.notes.iter().any(|note| note.code == PREDICATE_NOT_RECORDED));
    }

    #[test]
    fn sql_counted_off_stage_executions_are_named_without_inventing_families() {
        let records = cohort();
        let family_enrolments = family_enrolments(&records);
        let r = report_with_cohort(
            &records,
            ExperimentExecutionCohort {
                experiment: "alpha",
                focus: None,
                family_enrolments: &family_enrolments,
                off_stage_executions: 4,
            },
        );
        assert_eq!(exclusion_counts(&r)[STAGE_NOT_AFFECTED], (0, 4));
        assert_eq!(r.report.wall.coverage.measured, 40);
    }

    #[test]
    fn a_family_excluded_with_no_loaded_execution_does_not_invent_one() {
        let records = cohort();
        let mut enrolments = family_enrolments(&records);
        enrolments.push(FamilyEnrolmentRecord {
            family_root: "outside-window".into(),
            first_driver: Some("claude".into()),
            launch_arms: vec![RecordedLaunchArm::NotEnrolled],
        });
        let r = report_with_cohort(
            &records,
            ExperimentExecutionCohort {
                experiment: "alpha",
                focus: None,
                family_enrolments: &enrolments,
                off_stage_executions: 0,
            },
        );
        assert_eq!(exclusion_counts(&r)[FAMILY_NOT_ENROLLED], (1, 0));
        assert_eq!(r.report.wall.coverage.measured, 40);
    }
}
