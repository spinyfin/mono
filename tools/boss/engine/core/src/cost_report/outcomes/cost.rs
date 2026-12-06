//! Estimated USD for experiment arms, priced per run from that run's model
//! and four token classes against the engine rate table.
//!
//! Unpriced runs (no table entry, subscription driver, incomplete classes)
//! are counted and never treated as zero. A family is in the cost mean only
//! when every one of its merged-family runs priced. If an arm's unpriced
//! share of measured runs exceeds [`MAX_UNPRICED_SHARE_FOR_COST_DELTA`], the
//! cost delta is withheld as not comparable.

use boss_engine_storage_values::{CostRunRecord, FamilyOutcomeRecord};
use boss_protocol::FamilyOutcomeMetrics;
use boss_usage_report::{UsdOutcome, cause, trimmed_mean};

use super::TRIM_EACH_SIDE;

/// Maximum share of measured runs that may be unpriced in either arm before
/// the estimated-cost delta is marked not comparable. Below this, the
/// remaining priced families still produce a labelled estimate.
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
        let mut priced = true;
        let mut saw_unpriced = false;
        if family.runs.is_empty() {
            priced = false;
        }
        for run in &family.runs {
            match price_run(run) {
                RunPrice::Priced(value) => usd += value,
                RunPrice::Unpriced => {
                    priced = false;
                    saw_unpriced = true;
                }
                RunPrice::Unmeasured => priced = false,
            }
        }
        if priced {
            fold.family_usd.push(usd);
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

pub(super) fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let middle = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2.0
    })
}

pub(super) fn trimmed_mean_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut micros: Vec<i64> = values.iter().map(|usd| (usd * 1_000_000.0).round() as i64).collect();
    trimmed_mean(&mut micros, TRIM_EACH_SIDE).map(|micro| micro / 1_000_000.0)
}

/// Unpriced share of measured (priced + unpriced) runs; `None` when none
/// were priceable-or-unpriced.
pub(super) fn unpriced_share(priced: u64, unpriced: u64) -> Option<f64> {
    let denom = priced.saturating_add(unpriced);
    (denom > 0).then(|| unpriced as f64 / denom as f64)
}

/// Why the estimated-cost delta cannot be compared, if it cannot.
pub(super) fn cost_delta_shortfall(treatment: &FamilyOutcomeMetrics, control: &FamilyOutcomeMetrics) -> Option<String> {
    let treat_share = unpriced_share(treatment.priced_runs, treatment.unpriced_runs);
    let control_share = unpriced_share(control.priced_runs, control.unpriced_runs);
    let over = |arm: &str, priced: u64, unpriced: u64, share: Option<f64>| -> Option<String> {
        match share {
            None => Some(format!("{arm} has no priced runs")),
            Some(share) if share > MAX_UNPRICED_SHARE_FOR_COST_DELTA => {
                let pct = (share * 100.0).round() as u64;
                let cap = (MAX_UNPRICED_SHARE_FOR_COST_DELTA * 100.0).round() as u64;
                Some(format!(
                    "{arm} has {unpriced}/{} unpriced runs ({pct}%); need at most {cap}% unpriced per arm",
                    priced.saturating_add(unpriced),
                ))
            }
            Some(_) => None,
        }
    };
    match (
        over("treatment", treatment.priced_runs, treatment.unpriced_runs, treat_share),
        over("control", control.priced_runs, control.unpriced_runs, control_share),
    ) {
        (None, None) => {
            if treatment.estimated_usd_per_merged_family.is_none() {
                Some("treatment has no fully priced merged family".to_owned())
            } else if control.estimated_usd_per_merged_family.is_none() {
                Some("control has no fully priced merged family".to_owned())
            } else {
                None
            }
        }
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
}
