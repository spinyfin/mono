//! Estimated USD for experiment arms, priced per run from that run's model
//! and four token classes against the engine rate table.
//!
//! Unpriced runs (no table entry, no recorded model, incomplete classes) are
//! counted and never treated as zero. A family is in the cost mean only when
//! every one of its launched merged-family runs priced. If an arm's unpriced
//! share of measured runs or unpriced share of merged families exceeds
//! [`MAX_UNPRICED_SHARE_FOR_COST_DELTA`], the cost delta is withheld as not
//! comparable.
//!
//! Runs billed in provider credits (Kiro) have no per-token price. In dollar
//! views they are valued at a configured per-credit rate (derived, never
//! billing truth) and enter the cost mean like any other priced run; their
//! tokens stay excluded from every token figure. A credit-billed run with no
//! recorded credit amount has no dollar price: it is counted on its own, its
//! family stays out of the cost mean, and neither is in the priced share. A
//! family that also has an unpriced run still counts as unpriced.

use std::collections::BTreeMap;

use boss_engine_storage_values::{CostRunRecord, FamilyOutcomeRecord};
use boss_protocol::{AffectedStageRunStats, FamilyOutcomeMetrics};
use boss_usage_report::{UsdOutcome, cause, median, trimmed_mean};

use super::{StageScope, TRIM_EACH_SIDE, measurement, ratio, run_stage};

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
    /// Billed in provider credits with no recorded credit amount to value.
    CreditBilled,
    Unmeasured,
    /// Ended before an agent launched: it called no model.
    NeverLaunched,
}

/// Whether any run of the family launched an agent. A family with none has
/// nothing to price, and is never `$0.00`.
pub(super) fn has_launched_run(family: &FamilyOutcomeRecord) -> bool {
    family.runs.iter().any(|run| !crate::is_never_launched(run))
}

fn launched_runs(family: &FamilyOutcomeRecord) -> impl Iterator<Item = &CostRunRecord> {
    family
        .runs
        .iter()
        .chain(&family.post_merge_runs)
        .filter(|run| !crate::is_never_launched(run))
}

/// True when any launched pre-merge run is billed in provider credits.
pub(super) fn family_has_credit_billed_run(family: &FamilyOutcomeRecord) -> bool {
    family
        .runs
        .iter()
        .filter(|run| !crate::is_never_launched(run))
        .any(crate::is_credit_billed)
}

/// True when the family first launched on Kiro and has no token-billed run.
pub(super) fn family_is_kiro_only(family: &FamilyOutcomeRecord) -> bool {
    family.first_driver.as_deref() == Some(boss_protocol::DRIVER_SLUG_KIRO)
        && launched_runs(family).all(crate::is_credit_billed)
}

/// True when the family's first launched execution ran on Kiro.
pub(super) fn family_is_kiro_first(family: &FamilyOutcomeRecord) -> bool {
    family.first_driver.as_deref() == Some(boss_protocol::DRIVER_SLUG_KIRO)
}

/// Per-arm estimated-cost fold: run counts over the whole cohort, family
/// estimates only over fully priced merged families.
#[derive(Debug, Default)]
pub(super) struct ArmCostFold {
    pub runs: RunCostFold,
    pub family_usd: Vec<f64>,
    pub family_stage_usd: Vec<BTreeMap<&'static str, f64>>,
    pub merged_families_cost_unpriced: u64,
    pub merged_families_credit_billed: u64,
}

/// Estimated-cost fold over individual runs.
#[derive(Debug, Default)]
pub(super) struct RunCostFold {
    pub priced: Vec<f64>,
    pub unpriced: u64,
    pub credit_billed: u64,
    pub never_launched: u64,
}

/// Why a family that launched an agent has no total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CostGap {
    /// At least one run should have a price and does not.
    Unpriced,
    Unmeasured,
    /// Credit billing alone kept the family out.
    CreditBilled,
}

/// Pricing fold over one family's runs (either all runs or one stage's runs).
#[derive(Debug, Default)]
pub(super) struct FamilyCostFold {
    pub priced_runs: u64,
    pub unpriced_runs: u64,
    /// Total USD when every considered run priced (`None` when any considered
    /// run was unpriced, credit-billed or unmeasured, or when the family
    /// launched no run at all).
    pub total_usd: Option<f64>,
    pub by_stage: BTreeMap<&'static str, f64>,
    /// Set when `total_usd` is absent and the family launched an agent.
    pub gap: Option<CostGap>,
}

pub(super) fn price_run(run: &CostRunRecord, kiro_usd_per_credit: f64) -> RunPrice {
    if crate::is_never_launched(run) {
        return RunPrice::NeverLaunched;
    }
    match crate::price_cost_run_with_kiro_rate(run, kiro_usd_per_credit) {
        UsdOutcome::Estimate { usd, .. } => RunPrice::Priced(usd),
        UsdOutcome::Unpriceable(why) if why == cause::UNMEASURED => RunPrice::Unmeasured,
        UsdOutcome::Unpriceable(why) if why == cause::CREDIT_BILLED_UNPRICED => RunPrice::CreditBilled,
        UsdOutcome::Unpriceable(_) | UsdOutcome::NotRequested => RunPrice::Unpriced,
    }
}

/// Fold the pricing of one family's contributing runs. Pass `has_runs =
/// has_launched_run(family)` so a family that launched nothing is never priced
/// as `$0.00`, while a launched family with zero runs in a filtered stage is.
pub(super) fn fold_family_cost<'a>(
    has_runs: bool,
    runs: impl IntoIterator<Item = &'a CostRunRecord>,
    kiro_usd_per_credit: f64,
) -> FamilyCostFold {
    if !has_runs {
        return FamilyCostFold::default();
    }
    let mut priced_runs = 0u64;
    let mut unpriced_runs = 0u64;
    let mut usd = 0.0;
    let mut by_stage: BTreeMap<&'static str, f64> = BTreeMap::new();
    let (mut saw_credit_billed, mut saw_unmeasured) = (false, false);
    for run in runs {
        match price_run(run, kiro_usd_per_credit) {
            RunPrice::Priced(value) => {
                priced_runs += 1;
                usd += value;
                *by_stage.entry(run_stage(run)).or_default() += value;
            }
            RunPrice::Unpriced => unpriced_runs += 1,
            RunPrice::CreditBilled => saw_credit_billed = true,
            RunPrice::Unmeasured => saw_unmeasured = true,
            RunPrice::NeverLaunched => {}
        }
    }
    let gap = if unpriced_runs > 0 {
        Some(CostGap::Unpriced)
    } else if saw_unmeasured {
        Some(CostGap::Unmeasured)
    } else {
        saw_credit_billed.then_some(CostGap::CreditBilled)
    };
    FamilyCostFold {
        priced_runs,
        unpriced_runs,
        total_usd: gap.is_none().then_some(usd),
        by_stage,
        gap,
    }
}

pub(super) fn fold_arm_cost(
    cohort: &[&FamilyOutcomeRecord],
    merged: &[&FamilyOutcomeRecord],
    kiro_usd_per_credit: f64,
) -> ArmCostFold {
    let mut fold = ArmCostFold {
        runs: fold_run_costs(cohort.iter().flat_map(|family| family.runs.iter()), kiro_usd_per_credit),
        ..Default::default()
    };
    for family in merged {
        let family_cost = fold_family_cost(has_launched_run(family), &family.runs, kiro_usd_per_credit);
        if let Some(usd) = family_cost.total_usd {
            fold.family_usd.push(usd);
            fold.family_stage_usd.push(family_cost.by_stage);
        } else {
            fold.merged_families_cost_unpriced += u64::from(family_cost.gap == Some(CostGap::Unpriced));
            fold.merged_families_credit_billed += u64::from(family_cost.gap == Some(CostGap::CreditBilled));
        }
    }
    fold
}

pub(super) fn fold_run_costs<'a>(
    runs: impl IntoIterator<Item = &'a CostRunRecord>,
    kiro_usd_per_credit: f64,
) -> RunCostFold {
    let mut fold = RunCostFold::default();
    for run in runs {
        match price_run(run, kiro_usd_per_credit) {
            RunPrice::Priced(usd) => fold.priced.push(usd),
            RunPrice::Unpriced => fold.unpriced += 1,
            RunPrice::CreditBilled => fold.credit_billed += 1,
            RunPrice::NeverLaunched => fold.never_launched += 1,
            RunPrice::Unmeasured => {}
        }
    }
    fold
}

/// Per-run figures for an experiment's affected stage (or run-level predicate)
/// across all qualifying families in one arm or driver cohort. Runs without
/// tokens are counted in `runs` and under the reason they have none, and are
/// excluded from mean/median (never priced as zero).
pub(super) fn affected_stage_run_stats(
    qualifying: &[&FamilyOutcomeRecord],
    scope: StageScope<'_>,
    kiro_usd_per_credit: f64,
) -> AffectedStageRunStats {
    let mut runs = 0u64;
    let mut measured_tokens: Vec<i64> = Vec::new();
    for family in qualifying {
        for run in scope.matching_runs(family) {
            runs += 1;
            if let Some(measured) = measurement::measure_run(run) {
                measured_tokens.push(measured.tokens);
            }
        }
    }
    let runs_measured = measured_tokens.len() as u64;
    let total_measured_tokens: u64 = measured_tokens
        .iter()
        .map(|&tokens| u64::try_from(tokens).unwrap_or(0))
        .sum();
    let mean_tokens_per_run = ratio(total_measured_tokens, runs_measured);
    let median_tokens_per_run = median(&mut measured_tokens);
    let run_costs = fold_run_costs(
        qualifying.iter().flat_map(|family| scope.matching_runs(family)),
        kiro_usd_per_credit,
    );
    let priced_usd = run_costs.priced;
    let runs_per_qualifying_family = ratio(runs, qualifying.len() as u64);
    AffectedStageRunStats::builder()
        .stage(scope.primary_stage)
        .runs(runs)
        .runs_measured(runs_measured)
        .runs_unmeasured(runs - runs_measured - run_costs.credit_billed - run_costs.never_launched)
        .runs_credit_billed(run_costs.credit_billed)
        .runs_never_launched(run_costs.never_launched)
        .maybe_mean_tokens_per_run(mean_tokens_per_run)
        .maybe_median_tokens_per_run(median_tokens_per_run)
        .maybe_runs_per_qualifying_family(runs_per_qualifying_family)
        .runs_unpriced(run_costs.unpriced)
        .runs_priced(priced_usd.len() as u64)
        .maybe_mean_estimated_usd_per_run(mean(&priced_usd))
        .maybe_median_estimated_usd_per_run(median_f64(&priced_usd))
        .build()
}

/// States what the priced share leaves out, for readers that show the report's
/// notes and not these counts. `None` when it leaves nothing out.
pub(super) fn left_out_note(arm: &str, outcomes: &FamilyOutcomeMetrics) -> Option<String> {
    (outcomes.credit_billed_runs + outcomes.never_launched_runs > 0).then(|| {
        format!(
            "{arm}: {} credit-billed runs ({} merged families) have no recorded credit amount to value and {} runs never launched; \
             neither counts as unpriced.",
            outcomes.credit_billed_runs, outcomes.merged_families_credit_billed, outcomes.never_launched_runs
        )
    })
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

/// Reason an arm's estimated USD figure fails the comparability gate.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ArmCostShortfall {
    NoPricedRuns,
    UnpricedRunsShare { unpriced: u64, total: u64, share: f64 },
    UnpricedFamiliesShare { unpriced: u64, merged: u64, share: f64 },
    NoPricedEstimate,
}

/// `merged_families` is the token-billed merged families and how many of them
/// are unpriced: families excluded only by credit billing are in neither.
fn check_arm_cost_comparability(
    priced_runs: u64,
    unpriced_runs: u64,
    merged_families: Option<(u64, u64)>,
    has_priced_estimate: bool,
) -> Option<ArmCostShortfall> {
    match unpriced_share(priced_runs, unpriced_runs) {
        None => return Some(ArmCostShortfall::NoPricedRuns),
        Some(share) if share > MAX_UNPRICED_SHARE_FOR_COST_DELTA => {
            return Some(ArmCostShortfall::UnpricedRunsShare {
                unpriced: unpriced_runs,
                total: priced_runs.saturating_add(unpriced_runs),
                share,
            });
        }
        Some(_) => {}
    }
    if let Some((merged, merged_unpriced)) = merged_families
        && merged > 0
    {
        let family_share = merged_unpriced as f64 / merged as f64;
        if family_share > MAX_UNPRICED_SHARE_FOR_COST_DELTA {
            return Some(ArmCostShortfall::UnpricedFamiliesShare {
                unpriced: merged_unpriced,
                merged,
                share: family_share,
            });
        }
    }
    if !has_priced_estimate {
        return Some(ArmCostShortfall::NoPricedEstimate);
    }
    None
}

/// Whether an arm's estimated USD figure passes the unpriced-share and
/// coverage gates for delta comparison.
pub(super) fn cost_comparable(
    priced_runs: u64,
    unpriced_runs: u64,
    merged_families: Option<(u64, u64)>,
    has_priced_estimate: bool,
) -> bool {
    check_arm_cost_comparability(priced_runs, unpriced_runs, merged_families, has_priced_estimate).is_none()
}

fn arm_cost_shortfall(arm: &str, metrics: &FamilyOutcomeMetrics) -> Option<String> {
    let cap = (MAX_UNPRICED_SHARE_FOR_COST_DELTA * 100.0).round() as u64;
    match check_arm_cost_comparability(
        metrics.priced_runs,
        metrics.unpriced_runs,
        Some((
            metrics
                .merged_families
                .saturating_sub(metrics.merged_families_credit_billed),
            metrics.merged_families_cost_unpriced,
        )),
        metrics.estimated_usd_per_merged_family.is_some(),
    )? {
        ArmCostShortfall::NoPricedRuns => Some(format!("{arm} has no priced runs")),
        ArmCostShortfall::UnpricedRunsShare { unpriced, total, share } => {
            let pct = (share * 100.0).round() as u64;
            Some(format!(
                "{arm} has {unpriced}/{total} unpriced runs ({pct}%); need at most {cap}% unpriced per arm",
            ))
        }
        ArmCostShortfall::UnpricedFamiliesShare {
            unpriced,
            merged,
            share,
        } => {
            let pct = (share * 100.0).round() as u64;
            Some(format!(
                "{arm} has {unpriced}/{merged} merged families excluded from cost ({pct}%); need at most {cap}% unpriced per arm",
            ))
        }
        ArmCostShortfall::NoPricedEstimate => Some(format!("{arm} has no fully priced merged family")),
    }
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
    match check_arm_cost_comparability(
        stats.runs_priced,
        stats.runs_unpriced,
        None,
        stats.mean_estimated_usd_per_run.is_some(),
    )? {
        ArmCostShortfall::NoPricedRuns | ArmCostShortfall::NoPricedEstimate => {
            Some(format!("{arm} has no priced affected-stage runs"))
        }
        ArmCostShortfall::UnpricedRunsShare { unpriced, total, share } => {
            let pct = (share * 100.0).round() as u64;
            Some(format!(
                "{arm} has {unpriced}/{total} unpriced affected-stage runs ({pct}%); need at most {cap}% unpriced per arm",
            ))
        }
        ArmCostShortfall::UnpricedFamiliesShare { .. } => unreachable!("stage cost check omits merged families"),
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

    fn credit_billed_run() -> CostRunRecord {
        CostRunRecord::builder()
            .run_id("run")
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver("kiro")
            .model("claude-sonnet-5-5")
            .build()
    }

    /// Failed before its agent launched: no launch marker, model or usage.
    fn never_launched_run() -> CostRunRecord {
        CostRunRecord::builder()
            .run_id("run")
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("failed")
            .run_status("failed")
            .created_at_epoch_s(crate::TOKEN_CAPTURE_START_EPOCH_S)
            .driver("claude")
            .usage_unavailable("No provider token usage observed")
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
        match price_run(&run, crate::cost_pricing::KIRO_USD_PER_CREDIT) {
            RunPrice::Priced(usd) => {
                let expected = 2.0 + 10.0 + 2.50 + 0.10;
                assert!((usd - expected).abs() < 1e-9, "usd={usd} expected={expected}");
            }
            other => panic!("expected priced, got {other:?}"),
        }
    }

    #[test]
    fn unknown_model_is_unpriced_never_zero() {
        assert_eq!(
            price_run(&unpriced_run(), crate::cost_pricing::KIRO_USD_PER_CREDIT),
            RunPrice::Unpriced
        );
        let family = family_with(vec![unpriced_run()]);
        let fold = fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT);
        assert_eq!(fold.runs.priced.len(), 0);
        assert_eq!(fold.runs.unpriced, 1);
        assert!(fold.family_usd.is_empty());
        assert_eq!(fold.merged_families_cost_unpriced, 1);
    }

    #[test]
    fn mixed_priced_and_unpriced_runs_exclude_the_family_from_the_mean() {
        let family = family_with(vec![priced_run(1_000_000, 0, 0, 0), unpriced_run()]);
        let fold = fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT);
        assert_eq!(fold.runs.priced.len(), 1);
        assert_eq!(fold.runs.unpriced, 1);
        assert!(fold.family_usd.is_empty());
        assert_eq!(fold.merged_families_cost_unpriced, 1);
    }

    #[test]
    fn fully_priced_family_enters_the_mean() {
        let family = family_with(vec![priced_run(1_000_000, 0, 0, 0), priced_run(0, 1_000_000, 0, 0)]);
        let fold = fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT);
        assert_eq!(fold.runs.priced.len(), 2);
        assert_eq!(fold.runs.unpriced, 0);
        assert_eq!(fold.family_usd.len(), 1);
        assert!((fold.family_usd[0] - 12.0).abs() < 1e-9);
        assert_eq!(fold.merged_families_cost_unpriced, 0);
    }

    #[test]
    fn credit_billed_work_is_counted_on_its_own_and_outside_the_priced_share() {
        let token_billed = family_with(vec![priced_run(1_000_000, 0, 0, 0)]);
        let credits = family_with(vec![priced_run(1_000_000, 0, 0, 0), credit_billed_run()]);
        let both = [&token_billed, &credits];
        let fold = fold_arm_cost(&both, &both, crate::cost_pricing::KIRO_USD_PER_CREDIT);
        assert_eq!(
            (
                fold.runs.priced.len() as u64,
                fold.runs.unpriced,
                fold.runs.credit_billed
            ),
            (2, 0, 1)
        );
        assert_eq!(
            (fold.merged_families_cost_unpriced, fold.merged_families_credit_billed),
            (0, 1)
        );
        assert_eq!(fold.family_usd, [2.0], "a credit-billed family is in no dollar mean");

        let mut metrics = metrics_with(
            fold.runs.priced.len() as u64,
            fold.runs.unpriced,
            mean(&fold.family_usd),
        );
        metrics.merged_families = 2;
        metrics.merged_families_credit_billed = fold.merged_families_credit_billed;
        assert!(cost_delta_shortfall(&metrics, &metrics).is_none());
    }

    #[test]
    fn credit_billing_never_hides_an_unpriced_or_unpriceable_arm() {
        // An unpriced run in the same family keeps it in the gate.
        let family = family_with(vec![unpriced_run(), credit_billed_run()]);
        let fold = fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT);
        assert_eq!(
            (fold.merged_families_cost_unpriced, fold.merged_families_credit_billed),
            (1, 0)
        );

        // An arm with nothing but credits has no dollar figure to compare.
        let family = family_with(vec![credit_billed_run()]);
        let fold = fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT);
        let mut credits_only = metrics_with(
            fold.runs.priced.len() as u64,
            fold.runs.unpriced,
            mean(&fold.family_usd),
        );
        credits_only.merged_families_credit_billed = fold.merged_families_credit_billed;
        let reason = cost_delta_shortfall(&credits_only, &metrics_with(10, 0, Some(1.0))).unwrap();
        assert!(reason.contains("treatment has no priced runs"), "{reason}");
    }

    #[test]
    fn a_run_that_never_launched_does_not_block_its_familys_cost() {
        let family = family_with(vec![never_launched_run(), priced_run(1_000_000, 0, 0, 0)]);
        let fold = fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT);
        assert_eq!(fold.family_usd, [2.0]);
        assert_eq!(fold.runs.never_launched, 1);

        // A launched run without counters is a real gap, and a family that
        // launched nothing is unknown, not free.
        let mut unmeasured = never_launched_run();
        unmeasured.execution_model = Some("claude-sonnet-5-5".into());
        let family = family_with(vec![unmeasured, priced_run(1_000_000, 0, 0, 0)]);
        assert!(
            fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT)
                .family_usd
                .is_empty()
        );
        let family = family_with(vec![never_launched_run()]);
        assert!(
            fold_arm_cost(&[&family], &[&family], crate::cost_pricing::KIRO_USD_PER_CREDIT)
                .family_usd
                .is_empty()
        );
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
        let treat_fold = fold_arm_cost(&[&treat], &[&treat], crate::cost_pricing::KIRO_USD_PER_CREDIT);
        let control_fold = fold_arm_cost(&[&control], &[&control], crate::cost_pricing::KIRO_USD_PER_CREDIT);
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
        let fold = fold_arm_cost(&refs, &refs, crate::cost_pricing::KIRO_USD_PER_CREDIT);
        assert_eq!(fold.runs.priced.len(), 240);
        assert_eq!(fold.runs.unpriced, 10);
        assert_eq!(fold.merged_families_cost_unpriced, 10);
        assert!(fold.family_usd.is_empty());

        let mut treatment = metrics_with(
            fold.runs.priced.len() as u64,
            fold.runs.unpriced,
            mean(&fold.family_usd),
        );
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
