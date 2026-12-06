//! Estimated USD for experiment arms, priced per run from that run's model
//! and four token classes against the engine rate table.
//!
//! Unpriced runs (no table entry, subscription driver, incomplete classes)
//! are counted and never treated as zero. A family is in the cost mean only
//! when every one of its merged-family runs priced. If an arm's unpriced
//! share of measured runs or unpriced share of merged families exceeds
//! [`MAX_UNPRICED_SHARE_FOR_COST_DELTA`], the cost delta is withheld as not
//! comparable.

use std::collections::BTreeMap;

use boss_engine_storage_values::{CostRunRecord, FamilyOutcomeRecord};
use boss_protocol::{AffectedStageRunStats, FamilyOutcomeMetrics};
use boss_usage_report::{UsdOutcome, cause, median, trimmed_mean};

use super::{TRIM_EACH_SIDE, run_stage};

/// Maximum share of measured runs (or merged families excluded from the cost
/// mean) that may be unpriced in either arm before the estimated-cost delta is
/// marked not comparable. Below this, the remaining priced families still
/// produce a labelled estimate.
pub const MAX_UNPRICED_SHARE_FOR_COST_DELTA: f64 = 0.05;

/// How one run priced (or failed to).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum RunPrice {
    Priced(f64),
    Unpriced,
    Unmeasured,
}

/// Per-arm estimated-cost fold: run counts over the whole cohort, family
/// estimates only over fully priced merged families.
#[derive(Debug, Default)]
pub(super) struct ArmCostFold {
    pub priced_runs: u64,
    pub unpriced_runs: u64,
    pub family_usd: Vec<f64>,
    pub family_stage_usd: Vec<BTreeMap<&'static str, f64>>,
    pub merged_families_cost_unpriced: u64,
}

/// Per-run estimated-cost fold for an affected stage.
#[derive(Debug, Default)]
pub(super) struct RunCostFold {
    pub priced: Vec<f64>,
    pub unpriced: u64,
}

pub(super) fn price_run(run: &CostRunRecord) -> RunPrice {
    match crate::cost_report::price_cost_run(run) {
        UsdOutcome::Estimate { usd, .. } => RunPrice::Priced(usd),
        UsdOutcome::Unpriceable(why) if why == cause::UNMEASURED => RunPrice::Unmeasured,
        UsdOutcome::Unpriceable(_) | UsdOutcome::NotRequested => RunPrice::Unpriced,
    }
}

pub(super) fn fold_arm_cost(cohort: &[&FamilyOutcomeRecord], merged: &[&FamilyOutcomeRecord]) -> ArmCostFold {
    let mut fold = ArmCostFold::default();
    for family in cohort {
        for run in &family.runs {
            match price_run(run) {
                RunPrice::Priced(_) => fold.priced_runs += 1,
                RunPrice::Unpriced => fold.unpriced_runs += 1,
                RunPrice::Unmeasured => {}
            }
        }
    }
    for family in merged {
        let mut usd = 0.0;
        let mut by_stage: BTreeMap<&'static str, f64> = BTreeMap::new();
        let mut priced = true;
        let mut saw_unpriced = false;
        if family.runs.is_empty() {
            priced = false;
        }
        for run in &family.runs {
            match price_run(run) {
                RunPrice::Priced(value) => {
                    usd += value;
                    *by_stage.entry(run_stage(run)).or_default() += value;
                }
                RunPrice::Unpriced => {
                    priced = false;
                    saw_unpriced = true;
                }
                RunPrice::Unmeasured => priced = false,
            }
        }
        if priced {
            fold.family_usd.push(usd);
            fold.family_stage_usd.push(by_stage);
        } else if saw_unpriced {
            fold.merged_families_cost_unpriced += 1;
        }
    }
    fold
}

pub(super) fn fold_run_costs<'a>(runs: impl IntoIterator<Item = &'a CostRunRecord>) -> RunCostFold {
    let mut fold = RunCostFold::default();
    for run in runs {
        match price_run(run) {
            RunPrice::Priced(usd) => fold.priced.push(usd),
            RunPrice::Unpriced => fold.unpriced += 1,
            RunPrice::Unmeasured => {}
        }
    }
    fold
}

pub(super) fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        None
    } else {
        Some(values.iter().sum::<f64>() / values.len() as f64)
    }
}

fn to_micros(values: &[f64]) -> Vec<i64> {
    values.iter().map(|usd| (usd * 1_000_000.0).round() as i64).collect()
}

pub(super) fn median_f64(values: &[f64]) -> Option<f64> {
    let mut micros = to_micros(values);
    median(&mut micros).map(|micro| micro / 1_000_000.0)
}

pub(super) fn trimmed_mean_f64(values: &[f64]) -> Option<f64> {
    let mut micros = to_micros(values);
    trimmed_mean(&mut micros, TRIM_EACH_SIDE).map(|micro| micro / 1_000_000.0)
}

/// Unpriced share of measured (priced + unpriced) runs; `None` when none
/// were priceable-or-unpriced.
pub(super) fn unpriced_share(priced: u64, unpriced: u64) -> Option<f64> {
    let denom = priced.saturating_add(unpriced);
    (denom > 0).then(|| unpriced as f64 / denom as f64)
}

fn arm_cost_shortfall(arm: &str, metrics: &FamilyOutcomeMetrics) -> Option<String> {
    let cap = (MAX_UNPRICED_SHARE_FOR_COST_DELTA * 100.0).round() as u64;
    let run_share = unpriced_share(metrics.priced_runs, metrics.unpriced_runs);
    match run_share {
        None => return Some(format!("{arm} has no priced runs")),
        Some(share) if share > MAX_UNPRICED_SHARE_FOR_COST_DELTA => {
            let pct = (share * 100.0).round() as u64;
            return Some(format!(
                "{arm} has {}/{} unpriced runs ({pct}%); need at most {cap}% unpriced per arm",
                metrics.unpriced_runs,
                metrics.priced_runs.saturating_add(metrics.unpriced_runs),
            ));
        }
        Some(_) => {}
    }
    if metrics.merged_families > 0 {
        let family_share = metrics.merged_families_cost_unpriced as f64 / metrics.merged_families as f64;
        if family_share > MAX_UNPRICED_SHARE_FOR_COST_DELTA {
            let pct = (family_share * 100.0).round() as u64;
            return Some(format!(
                "{arm} has {}/{} merged families excluded from cost ({pct}%); need at most {cap}% unpriced per arm",
                metrics.merged_families_cost_unpriced, metrics.merged_families,
            ));
        }
    }
    if metrics.estimated_usd_per_merged_family.is_none() {
        return Some(format!("{arm} has no fully priced merged family"));
    }
    None
}

/// Why the whole-family estimated-cost delta cannot be compared, if it cannot.
pub(super) fn cost_delta_shortfall(treatment: &FamilyOutcomeMetrics, control: &FamilyOutcomeMetrics) -> Option<String> {
    match (
        arm_cost_shortfall("treatment", treatment),
        arm_cost_shortfall("control", control),
    ) {
        (None, None) => None,
        (Some(t), None) => Some(t),
        (None, Some(c)) => Some(c),
        (Some(t), Some(c)) => Some(format!("{t}; {c}")),
    }
}

fn arm_stage_cost_shortfall(arm: &str, stats: &AffectedStageRunStats) -> Option<String> {
    let cap = (MAX_UNPRICED_SHARE_FOR_COST_DELTA * 100.0).round() as u64;
    match unpriced_share(stats.runs_priced, stats.runs_unpriced) {
        None => Some(format!("{arm} has no priced affected-stage runs")),
        Some(share) if share > MAX_UNPRICED_SHARE_FOR_COST_DELTA => {
            let pct = (share * 100.0).round() as u64;
            Some(format!(
                "{arm} has {}/{} unpriced affected-stage runs ({pct}%); need at most {cap}% unpriced per arm",
                stats.runs_unpriced,
                stats.runs_priced.saturating_add(stats.runs_unpriced),
            ))
        }
        Some(_) => stats
            .mean_estimated_usd_per_run
            .is_none()
            .then(|| format!("{arm} has no priced affected-stage runs")),
    }
}

/// Why the affected-stage per-run estimated-cost delta cannot be compared,
/// gated strictly on the affected stage's own priced/unpriced run counts.
pub(super) fn affected_stage_cost_delta_shortfall(
    treatment: &AffectedStageRunStats,
    control: &AffectedStageRunStats,
) -> Option<String> {
    match (
        arm_stage_cost_shortfall("treatment", treatment),
        arm_stage_cost_shortfall("control", control),
    ) {
        (None, None) => None,
        (Some(t), None) => Some(t),
        (None, Some(c)) => Some(c),
        (Some(t), Some(c)) => Some(format!("{t}; {c}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_storage_values::{CostRunRecord, FamilyOutcomeRecord, RecordedLaunchArm};

    fn priced_run(input: i64, output: i64, cache_creation: i64, cache_read: i64) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id("run")
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver("claude")
            .model("claude-sonnet-5-5")
            .input_tokens(input)
            .output_tokens(output)
            .cache_creation_tokens(cache_creation)
            .cache_read_tokens(cache_read)
            .build()
    }

    fn unpriced_run() -> CostRunRecord {
        CostRunRecord::builder()
            .run_id("run")
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver("claude")
            .model("mystery-model")
            .input_tokens(1_000)
            .output_tokens(1_000)
            .cache_creation_tokens(0)
            .cache_read_tokens(0)
            .build()
    }

    fn family_with(runs: Vec<CostRunRecord>) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root("root")
            .launch_arms(vec![RecordedLaunchArm::Arm("treatment".into())])
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(runs)
            .build()
    }

    fn metrics_with(priced: u64, unpriced: u64, usd: Option<f64>) -> FamilyOutcomeMetrics {
        FamilyOutcomeMetrics::builder()
            .families(1)
            .merged_families(1)
            .ci_observed_families(0)
            .first_attempt_ci_passes(0)
            .revisions_before_merge(0)
            .revisions(0)
            .review_batches(0)
            .review_findings(0)
            .post_merge_followups(0)
            .merged_cost(
                boss_protocol::CostMeasurement::builder()
                    .estimated_usd_partial(false)
                    .runs_measured(0)
                    .runs_total(0)
                    .runs_unmeasured(0)
                    .runs_zero(0)
                    .total_tokens(0)
                    .build(),
            )
            .priced_runs(priced)
            .unpriced_runs(unpriced)
            .maybe_estimated_usd_per_merged_family(usd)
            .build()
    }

    #[test]
    fn per_class_pricing_uses_the_run_model_and_four_token_classes() {
        // Sonnet: $2 input, $10 output, $2.50 cache write, $0.10 cache read per million.
        let run = priced_run(1_000_000, 1_000_000, 1_000_000, 1_000_000);
        match price_run(&run) {
            RunPrice::Priced(usd) => {
                let expected = 2.0 + 10.0 + 2.50 + 0.10;
                assert!((usd - expected).abs() < 1e-9, "usd={usd} expected={expected}");
            }
            other => panic!("expected priced, got {other:?}"),
        }
    }

    #[test]
    fn unknown_model_is_unpriced_never_zero() {
        assert_eq!(price_run(&unpriced_run()), RunPrice::Unpriced);
        let family = family_with(vec![unpriced_run()]);
        let fold = fold_arm_cost(&[&family], &[&family]);
        assert_eq!(fold.priced_runs, 0);
        assert_eq!(fold.unpriced_runs, 1);
        assert!(fold.family_usd.is_empty());
        assert_eq!(fold.merged_families_cost_unpriced, 1);
    }

    #[test]
    fn mixed_priced_and_unpriced_runs_exclude_the_family_from_the_mean() {
        let family = family_with(vec![priced_run(1_000_000, 0, 0, 0), unpriced_run()]);
        let fold = fold_arm_cost(&[&family], &[&family]);
        assert_eq!(fold.priced_runs, 1);
        assert_eq!(fold.unpriced_runs, 1);
        assert!(fold.family_usd.is_empty());
        assert_eq!(fold.merged_families_cost_unpriced, 1);
    }

    #[test]
    fn fully_priced_family_enters_the_mean() {
        let family = family_with(vec![priced_run(1_000_000, 0, 0, 0), priced_run(0, 1_000_000, 0, 0)]);
        let fold = fold_arm_cost(&[&family], &[&family]);
        assert_eq!(fold.priced_runs, 2);
        assert_eq!(fold.unpriced_runs, 0);
        assert_eq!(fold.family_usd.len(), 1);
        assert!((fold.family_usd[0] - 12.0).abs() < 1e-9);
        assert_eq!(fold.merged_families_cost_unpriced, 0);
    }

    #[test]
    fn cost_delta_is_not_comparable_when_unpriced_share_exceeds_the_cap() {
        // 1 unpriced of 10 measured = 10% > 5%.
        let treatment = metrics_with(9, 1, Some(1.0));
        let control = metrics_with(10, 0, Some(2.0));
        let reason = cost_delta_shortfall(&treatment, &control).expect("not comparable");
        assert!(reason.contains("treatment"), "{reason}");
        assert!(reason.contains("unpriced"), "{reason}");
        assert!(cost_delta_shortfall(&control, &control).is_none());
    }

    #[test]
    fn cost_delta_is_not_comparable_when_an_arm_has_no_priced_family() {
        let treatment = metrics_with(10, 0, None);
        let control = metrics_with(10, 0, Some(1.0));
        let reason = cost_delta_shortfall(&treatment, &control).expect("not comparable");
        assert!(
            reason.contains("treatment has no fully priced merged family"),
            "{reason}"
        );
    }

    #[test]
    fn treatment_minus_control_delta_is_the_difference_of_priced_means() {
        let treat = family_with(vec![priced_run(1_000_000, 0, 0, 0)]); // $2
        let control = family_with(vec![priced_run(0, 1_000_000, 0, 0)]); // $10
        let treat_fold = fold_arm_cost(&[&treat], &[&treat]);
        let control_fold = fold_arm_cost(&[&control], &[&control]);
        let delta = mean(&treat_fold.family_usd).unwrap() - mean(&control_fold.family_usd).unwrap();
        assert!((delta - -8.0).abs() < 1e-9, "delta={delta}");
    }

    #[test]
    fn cost_delta_is_withheld_when_few_runs_are_unpriced_but_many_merged_families_are_excluded() {
        // 10 families each holding 24 priced runs + 1 unpriced run = 10/250 (4% of runs, <= 5%),
        // yet 10/10 (100% of merged families) are excluded from the cost mean.
        let families: Vec<FamilyOutcomeRecord> = (0..10)
            .map(|_| {
                let mut runs: Vec<CostRunRecord> = (0..24).map(|_| priced_run(1_000_000, 0, 0, 0)).collect();
                runs.push(unpriced_run());
                family_with(runs)
            })
            .collect();
        let refs: Vec<&FamilyOutcomeRecord> = families.iter().collect();
        let fold = fold_arm_cost(&refs, &refs);
        assert_eq!(fold.priced_runs, 240);
        assert_eq!(fold.unpriced_runs, 10);
        assert_eq!(fold.merged_families_cost_unpriced, 10);
        assert!(fold.family_usd.is_empty());

        let mut treatment = metrics_with(fold.priced_runs, fold.unpriced_runs, mean(&fold.family_usd));
        treatment.merged_families = 10;
        treatment.merged_families_cost_unpriced = fold.merged_families_cost_unpriced;
        let control = metrics_with(250, 0, Some(2.0));
        let reason = cost_delta_shortfall(&treatment, &control).expect("must withhold 100% family exclusion");
        assert!(reason.contains("10/10 merged families excluded from cost"), "{reason}");

        // Even if one extra family is fully priced (so the arm has a non-None mean),
        // 10/11 (91%) merged families excluded still withholds the cost delta despite 10/275 (3.6%) unpriced runs.
        let mut treatment_with_one_priced = metrics_with(265, 10, Some(2.0));
        treatment_with_one_priced.merged_families = 11;
        treatment_with_one_priced.merged_families_cost_unpriced = 10;
        let reason = cost_delta_shortfall(&treatment_with_one_priced, &control)
            .expect("must withhold 91% family exclusion even when mean exists");
        assert!(reason.contains("10/11 merged families excluded from cost"), "{reason}");
    }

    #[test]
    fn affected_stage_cost_delta_shortfall_gates_on_stage_coverage_only() {
        let stage = |priced: u64, unpriced: u64, mean_usd: Option<f64>| {
            AffectedStageRunStats::builder()
                .stage("post_merge_review")
                .runs(priced + unpriced)
                .runs_measured(priced + unpriced)
                .runs_unmeasured(0)
                .runs_priced(priced)
                .runs_unpriced(unpriced)
                .maybe_mean_estimated_usd_per_run(mean_usd)
                .build()
        };
        assert!(affected_stage_cost_delta_shortfall(&stage(20, 0, Some(1.0)), &stage(20, 1, Some(1.5))).is_none());
        let reason = affected_stage_cost_delta_shortfall(&stage(1, 9, Some(1.0)), &stage(20, 0, Some(1.5)))
            .expect("90% unpriced affected stage must be withheld");
        assert!(reason.contains("9/10 unpriced affected-stage runs"), "{reason}");
        let no_priced = affected_stage_cost_delta_shortfall(&stage(0, 0, None), &stage(20, 0, Some(1.5)))
            .expect("no priced runs must be withheld");
        assert!(
            no_priced.contains("treatment has no priced affected-stage runs"),
            "{no_priced}"
        );
    }
}
