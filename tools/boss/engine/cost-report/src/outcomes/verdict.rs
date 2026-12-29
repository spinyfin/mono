//! Descriptive token signal using the report's primary outcome. For stages
//! measured before merge that is tokens per finished (merged) family; stages
//! that only run after merge retain the affected-stage mean per run. Families
//! are the independent units, including when a family has many runs.
use std::collections::BTreeSet;

use super::cost::{
    CostGap, cost_comparable, family_has_credit_billed_run, family_is_kiro_first, family_is_kiro_only,
    fold_family_cost, fold_run_costs, has_launched_run,
};
use super::measurement::{
    ClassCoverage, family_has_settled_execution, measure_family_runs, measure_run, run_is_settled,
};
use super::verdict_guards::{
    self, ArmUnits, CacheWriteComparison, CacheWriteReporting, GuardInputs, Interval, compare_cache_writes,
};
use super::{
    CONTROL, Enrolment, ExperimentOutcomesOptions, FamilyOutcomeRecord, MIN_COMPARABLE_FAMILIES_PER_ARM, StageScope,
    TREATMENT, enrolment, run_stage,
};
use boss_feature_flags::ExperimentPrimaryMetric;
use boss_protocol::{ExperimentVerdict, ExperimentVerdictState};

#[cfg(test)]
#[path = "verdict_stability_tests.rs"]
mod stability_tests;

#[derive(Clone)]
pub(super) struct GuardrailCheck {
    pub unit: String,
    pub required_per_arm: u64,
    pub treatment_observed: u64,
    pub control_observed: u64,
    pub observed_unknown: bool,
}

pub(super) struct SampleRatioCheck {
    pub treatment_families: u64,
    pub control_families: u64,
    pub two_sided_p_value: Option<f64>,
    /// Same cutoff health.rs uses to set `ratio_warning`.
    pub warning_p_value: f64,
}

#[derive(Clone, Copy)]
pub(super) struct ReviewBatchesCheck {
    pub treatment_per_pr: f64,
    pub control_per_pr: f64,
}

#[derive(Default)]
pub(super) struct VerdictContext {
    /// Judge with the earlier rules: any gap or class difference stops a
    /// verdict, which then reads "No clear difference".
    pub legacy_rules: bool,
    pub ratio_warning: bool,
    pub sample_ratio: Option<SampleRatioCheck>,
    pub guardrail: Option<GuardrailCheck>,
    pub review_batches: Option<ReviewBatchesCheck>,
}

#[derive(Clone, Copy)]
enum HeadlineMetric<'a> {
    TokensPerMergedFamily,
    StagePerFinishedFamily(&'a str),
    StagePerRun(&'a str),
}

impl HeadlineMetric<'_> {
    fn label(&self) -> String {
        match self {
            Self::TokensPerMergedFamily => "Mean tokens / merged family".to_owned(),
            Self::StagePerFinishedFamily(stage) => {
                format!("{} · mean tokens / finished family", stage.replace('_', " "))
            }
            Self::StagePerRun(stage) => format!("{} · mean tokens / run", stage.replace('_', " ")),
        }
    }

    fn phrase(&self) -> String {
        match self {
            Self::TokensPerMergedFamily => "per merged family".to_owned(),
            Self::StagePerFinishedFamily(stage) => {
                format!("per {} finished family", stage.replace('_', " "))
            }
            Self::StagePerRun(stage) => format!("per {} run", stage.replace('_', " ")),
        }
    }

    fn unit_noun(&self) -> &'static str {
        match self {
            Self::TokensPerMergedFamily | Self::StagePerFinishedFamily(_) => "family",
            Self::StagePerRun(_) => "run",
        }
    }

    fn is_per_run(&self) -> bool {
        matches!(self, Self::StagePerRun(_))
    }

    fn units(&self) -> &'static str {
        if self.is_per_run() { "runs" } else { "families" }
    }
}

#[derive(Default, bon::Builder)]
struct Sample {
    // (token sum, denominator), one entry per independent family. The
    // denominator is one for family totals and measured runs for per-run.
    #[builder(default)]
    families: Vec<(f64, f64)>,
    #[builder(default)]
    comparison_families: u64,
    #[builder(default)]
    unmeasured_runs: u64,
    #[builder(default)]
    unmeasured_families: u64,
    /// Families left out of `families` because one of their runs is partly
    /// measured. Zero under the legacy rules, which count such a family.
    #[builder(default)]
    partial_families: u64,
    #[builder(default)]
    classes: ClassCoverage,
    /// Cache-write reporting of the runs counted in `families`.
    #[builder(default)]
    writes: CacheWriteReporting,
    #[builder(default)]
    priced_usd: Vec<(f64, f64)>,
    #[builder(default)]
    priced_runs: u64,
    #[builder(default)]
    unpriced_runs: u64,
    #[builder(default)]
    unpriced_families: u64,
    /// Merged families kept out of the cost mean by credit billing alone.
    #[builder(default)]
    credit_billed_families: u64,
    #[builder(default)]
    merged_families: u64,
}

impl Sample {
    fn mean(&self) -> Option<f64> {
        let weight: f64 = self.families.iter().map(|v| v.1).sum();
        (weight > 0.0).then(|| self.families.iter().map(|v| v.0).sum::<f64>() / weight)
    }

    // Cluster-robust delta-method variance of a ratio of sums. This reduces
    // to the usual variance of a mean for one observation per family.
    fn variance(&self, mean: f64) -> f64 {
        let n = self.families.len() as f64;
        let weight: f64 = self.families.iter().map(|v| v.1).sum();
        let residuals: f64 = self
            .families
            .iter()
            .map(|(sum, count)| (sum - mean * count).powi(2))
            .sum();
        n / (n - 1.0) * residuals / weight.powi(2)
    }

    fn note_coverage(&mut self, present: BTreeSet<&'static str>, missing: BTreeSet<&'static str>) {
        self.classes.note(present, missing);
    }

    fn blocking_partial_runs(&self) -> u64 {
        self.classes.blocking_partial_runs()
    }

    fn incomplete(&self) -> u64 {
        self.unmeasured_runs + self.unmeasured_families + self.blocking_partial_runs()
    }

    /// Families for a per-family metric, runs for a per-run one.
    fn units(&self, per_run: bool) -> ArmUnits {
        if per_run {
            ArmUnits {
                measured: self.families.iter().map(|v| v.1).sum::<f64>() as u64,
                left_out: self.unmeasured_runs + self.blocking_partial_runs(),
            }
        } else {
            ArmUnits {
                measured: self.families.len() as u64,
                left_out: self.unmeasured_families + self.partial_families,
            }
        }
    }

    fn usd_mean(&self, per_run: bool) -> Option<f64> {
        let weight: f64 = self.priced_usd.iter().map(|v| v.1).sum();
        let merged = (!per_run).then_some((
            self.merged_families.saturating_sub(self.credit_billed_families),
            self.unpriced_families,
        ));
        if !cost_comparable(self.priced_runs, self.unpriced_runs, merged, weight > 0.0) {
            return None;
        }
        Some(self.priced_usd.iter().map(|v| v.0).sum::<f64>() / weight)
    }

    fn coverage_counts(&self) -> String {
        let runs = |count: u64| {
            if count == 1 {
                "1 run".to_owned()
            } else {
                format!("{count} runs")
            }
        };
        let families = |count: u64| {
            if count == 1 {
                "1 family".to_owned()
            } else {
                format!("{count} families")
            }
        };
        format!(
            "{} unmeasured/credit-billed, {} unmeasured merged, {} partially measured",
            runs(self.unmeasured_runs),
            families(self.unmeasured_families),
            runs(self.blocking_partial_runs()),
        )
    }
}

/// How `sample` turns recorded runs into token totals.
#[derive(Clone, Copy)]
struct Counting {
    /// The earlier rules, which count a partly measured run as it stands.
    legacy_rules: bool,
    /// Take separately reported cache writes out of every total.
    without_cache_writes: bool,
}

/// Keep a measured family's headline total. A family that never ran the
/// headline stage is a real zero in the per-finished-family mean, not a
/// missing value. Unmeasured and partial runs in other stages do not count:
/// they do not contribute to the headline.
fn add_finished_family(sample: &mut Sample, family: &FamilyOutcomeRecord, stage: Option<&str>, counting: Counting) {
    sample.merged_families += 1;
    if !has_launched_run(family) {
        if family_is_kiro_first(family) {
            sample.credit_billed_families += 1;
        } else {
            sample.unmeasured_families += 1;
        }
        return;
    }
    let launched: Vec<_> = family
        .runs
        .iter()
        .filter(|run| !crate::is_never_launched(run))
        .collect();
    // Credit membership is the family's launched runs, not the headline stage
    // slice: a Kiro-only family with no run in this stage is not a 0-token,
    // $0.00 observation.
    let credit_billed = launched.iter().any(|run| crate::is_credit_billed(run));
    let stage_runs: Vec<_> = launched
        .iter()
        .copied()
        .filter(|run| stage.is_none_or(|stage| run_stage(run) == stage))
        .collect();
    if !credit_billed {
        let partial_before = sample.blocking_partial_runs();
        let (tokens, unmeasured) = measure_family_runs(stage_runs.iter().copied(), &mut sample.classes);
        let partial = sample.blocking_partial_runs() > partial_before;
        // A token-billed family with no runs in this stage contributes a real zero.
        let tokens = if stage_runs.is_empty() { Some(0) } else { tokens };
        sample.unmeasured_runs += unmeasured;
        match tokens {
            None => sample.unmeasured_families += 1,
            Some(_) if partial && !counting.legacy_rules => sample.partial_families += 1,
            Some(tokens) => {
                let mut removed = 0;
                for run in &stage_runs {
                    removed += sample.writes.count(run, counting.without_cache_writes);
                }
                sample.families.push(((tokens - removed) as f64, 1.0));
            }
        }
    }
    if family_is_kiro_first(family) || launched.iter().all(|run| crate::is_credit_billed(run)) {
        sample.credit_billed_families += 1;
        return;
    }
    let family_cost = fold_family_cost(true, stage_runs.iter().copied());
    sample.priced_runs += family_cost.priced_runs;
    sample.unpriced_runs += family_cost.unpriced_runs;
    if let Some(usd) = family_cost.total_usd {
        sample.priced_usd.push((usd, 1.0));
    } else if family_cost.gap == Some(CostGap::Unpriced) {
        sample.unpriced_families += 1;
    } else if family_cost.gap == Some(CostGap::CreditBilled) {
        sample.credit_billed_families += 1;
    }
}

fn sample(
    families: &[&FamilyOutcomeRecord],
    arm: &str,
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    metric: HeadlineMetric<'_>,
    counting: Counting,
) -> Sample {
    let mut sample = Sample::default();
    let run_scope = matches!(metric, HeadlineMetric::StagePerRun(_))
        .then(|| scope.expect("per-run headline metric requires a stage scope"));
    for family in families.iter().copied().filter(|family| {
        family.exclusion.is_none()
            && enrolment(family, options.applicable_drivers, options.enrol_kiro) == Enrolment::Arm(arm)
            && (!options.reached_stage || scope.is_none_or(|s| s.family_qualifies(family)))
    }) {
        // A run row can be marked completed as soon as its worker is spawned.
        // Only execution status fences live token capture. For family totals,
        // wait for every contributing execution rather than summing a partial
        // family. Per-run stages can retain earlier settled runs in a family.
        let settled = |run: &&super::CostRunRecord| run_is_settled(run);
        let contributing: Vec<_> = match metric {
            HeadlineMetric::TokensPerMergedFamily => family.runs.iter().collect(),
            HeadlineMetric::StagePerFinishedFamily(stage) => {
                family.runs.iter().filter(|run| run_stage(run) == stage).collect()
            }
            HeadlineMetric::StagePerRun(_) => run_scope.unwrap().matching_runs(family),
        };
        if !options.legacy_live_verdict {
            let eligible = match metric {
                HeadlineMetric::StagePerRun(_) => contributing.iter().any(settled),
                _ => family.merged && contributing.iter().all(settled),
            };
            if !eligible {
                continue;
            }
        }
        if !family_is_kiro_only(family) {
            sample.comparison_families += 1;
        }
        match metric {
            HeadlineMetric::TokensPerMergedFamily => {
                if family.merged {
                    add_finished_family(&mut sample, family, None, counting);
                }
            }
            HeadlineMetric::StagePerFinishedFamily(stage) => {
                if family.merged {
                    add_finished_family(&mut sample, family, Some(stage), counting);
                }
            }
            HeadlineMetric::StagePerRun(stage) => {
                debug_assert_eq!(run_scope.unwrap().primary_stage, stage);
                // Pre-merge credit billing excludes the whole family. Post-merge
                // credit billing matters only when the measured stage includes it.
                let credit_billed = family_has_credit_billed_run(family)
                    || contributing
                        .iter()
                        .any(|run| !crate::is_never_launched(run) && crate::is_credit_billed(run));
                let settled_runs: Vec<_> = contributing
                    .into_iter()
                    .filter(|run| (options.legacy_live_verdict || settled(run)) && !crate::is_never_launched(run))
                    .collect();
                if !credit_billed {
                    let (mut tokens, mut runs) = (0i64, 0u64);
                    for run in &settled_runs {
                        match measure_run(run) {
                            Some(measured) => {
                                let partial = !measured.missing.is_empty();
                                sample.note_coverage(measured.present, measured.missing);
                                if partial && !counting.legacy_rules {
                                    continue;
                                }
                                tokens += measured.tokens - sample.writes.count(run, counting.without_cache_writes);
                                runs += 1;
                            }
                            None => sample.unmeasured_runs += 1,
                        }
                    }
                    if runs > 0 {
                        sample.families.push((tokens as f64, runs as f64));
                    }
                }
                if family_is_kiro_first(family) {
                    continue;
                }
                let run_costs = fold_run_costs(settled_runs.iter().copied());
                sample.priced_runs += run_costs.priced.len() as u64;
                sample.unpriced_runs += run_costs.unpriced;
                if !run_costs.priced.is_empty() {
                    sample
                        .priced_usd
                        .push((run_costs.priced.iter().sum(), run_costs.priced.len() as f64));
                }
            }
        }
    }
    // Canonical summation order makes the interval bit-for-bit repeatable
    // even when a storage reader supplies the same families in another order.
    sample
        .families
        .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    sample
}

fn coverage_detail(t: &Sample, c: &Sample) -> String {
    format!(
        "Incomplete token coverage (treatment: {}; control: {}); measured-only interval cannot establish a clear signal.",
        t.coverage_counts(),
        c.coverage_counts()
    )
}

fn incomplete_so_far(t: &Sample, c: &Sample) -> String {
    format!(
        "Incomplete token coverage so far (treatment: {}; control: {}).",
        t.coverage_counts(),
        c.coverage_counts()
    )
}

pub(super) fn build(
    families: &[&FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
    scope: Option<StageScope<'_>>,
    context: &VerdictContext,
) -> ExperimentVerdict {
    let metric = match scope {
        None => HeadlineMetric::TokensPerMergedFamily,
        Some(scope) => match scope.primary_metric() {
            ExperimentPrimaryMetric::TokensPerFinishedFamily => {
                HeadlineMetric::StagePerFinishedFamily(scope.primary_stage)
            }
            ExperimentPrimaryMetric::TokensPerRun => HeadlineMetric::StagePerRun(scope.primary_stage),
        },
    };
    let arms = |counting| {
        (
            sample(families, TREATMENT, options, scope, metric, counting),
            sample(families, CONTROL, options, scope, metric, counting),
        )
    };
    let mut counting = Counting {
        legacy_rules: context.legacy_rules,
        without_cache_writes: false,
    };
    let (mut treatment, mut control) = arms(counting);
    if !context.legacy_rules
        && compare_cache_writes(&treatment.writes, &control.writes) == CacheWriteComparison::WithoutCacheWrites
    {
        counting.without_cache_writes = true;
        (treatment, control) = arms(counting);
    }
    // Randomization uses settled enrolled families, independently of merge or stage reach.
    let settled_enrolled = |arm| {
        families
            .iter()
            .copied()
            .filter(|family| {
                enrolment(family, options.applicable_drivers, options.enrol_kiro) == Enrolment::Arm(arm)
                    && family_has_settled_execution(family)
            })
            .count() as u64
    };
    let settled_context;
    let context = if options.legacy_live_verdict {
        context
    } else {
        let treatment_families = settled_enrolled(TREATMENT);
        let control_families = settled_enrolled(CONTROL);
        let ratio = super::health::sample_ratio(
            treatment_families,
            control_families,
            super::health::expected_treatment_share(options),
        );
        settled_context = VerdictContext {
            legacy_rules: context.legacy_rules,
            ratio_warning: ratio.warning,
            sample_ratio: Some(SampleRatioCheck {
                treatment_families,
                control_families,
                two_sided_p_value: ratio.two_sided_p_value,
                warning_p_value: super::health::SAMPLE_RATIO_WARNING_P_VALUE,
            }),
            guardrail: context.guardrail.clone(),
            review_batches: context.review_batches,
        };
        &settled_context
    };
    summarize(&treatment, &control, metric, context)
}

fn trim_trailing_zeros(mut s: String) -> String {
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

fn format_compact_tokens(tokens: f64) -> String {
    let abs = tokens.abs();
    if abs >= 1_000_000.0 {
        format!("{}M", trim_trailing_zeros(format!("{:.2}", abs / 1_000_000.0)))
    } else if abs >= 10_000.0 {
        format!("{:.0}k", (abs / 1_000.0).round())
    } else if abs >= 1_000.0 {
        format!("{}k", trim_trailing_zeros(format!("{:.1}", abs / 1_000.0)))
    } else {
        format!("{:.0}", abs.round())
    }
}

fn format_usd_per_unit(usd_abs: f64, unit_noun: &str) -> String {
    if usd_abs > 0.0 && usd_abs < 0.005 {
        format!("≈<$0.01/{unit_noun}")
    } else {
        format!("≈${usd_abs:.2}/{unit_noun}")
    }
}

fn format_usd_delta(usd_delta: f64, unit_noun: &str) -> String {
    let amount = format_usd_per_unit(usd_delta.abs(), unit_noun);
    if usd_delta > 0.0 {
        format!("{amount} more")
    } else if usd_delta < 0.0 {
        format!("{amount} less")
    } else {
        amount
    }
}

/// Format a p-value so rounding cannot make it look equal to `threshold` or zero.
fn format_p_value(p: f64, threshold: f64) -> String {
    if p == 0.0 {
        return "0".to_owned();
    }
    if p > 0.0 && p < 0.001 {
        return format!("{p:.2e}");
    }
    for digits in 3..=12 {
        let text = format!("{p:.digits$}");
        let Ok(rounded) = text.parse::<f64>() else {
            continue;
        };
        if rounded > 0.0 && (rounded < threshold) == (p < threshold) {
            return trim_trailing_zeros(text);
        }
    }
    format!("{p:.2e}")
}

fn format_threshold(threshold: f64) -> String {
    trim_trailing_zeros(format!("{threshold}"))
}

fn format_srm_detail(context: &VerdictContext) -> String {
    match &context.sample_ratio {
        Some(sr) => match sr.two_sided_p_value {
            Some(p) => format!(
                "{} treatment vs {} control families, p={} < {}",
                sr.treatment_families,
                sr.control_families,
                format_p_value(p, sr.warning_p_value),
                format_threshold(sr.warning_p_value),
            ),
            None => format!(
                "{} treatment vs {} control families",
                sr.treatment_families, sr.control_families
            ),
        },
        None => "sample-ratio warning".to_owned(),
    }
}

fn coverage_summary(t: &Sample, c: &Sample, incomparable: bool) -> String {
    if incomparable && t.incomplete() + c.incomplete() == 0 {
        "arms report different token classes".to_owned()
    } else {
        let counts = format!("treatment: {}; control: {}", t.coverage_counts(), c.coverage_counts());
        if incomparable {
            format!("{counts}; arms report different token classes")
        } else {
            counts
        }
    }
}

fn format_guardrail_clause(context: &VerdictContext) -> String {
    let review_clause = context.review_batches.map(|r| {
        let diff = r.treatment_per_pr - r.control_per_pr;
        let rounded = (diff * 100.0).round() / 100.0;
        let delta = if rounded == 0.0 {
            "0.00".to_owned()
        } else {
            format!("{rounded:+.2}")
        };
        format!(
            "review batches/PR {delta} (treatment {:.2} vs control {:.2})",
            r.treatment_per_pr, r.control_per_pr
        )
    });

    let gate_clause = context.guardrail.as_ref().map(|g| {
        let min_obs = g.treatment_observed.min(g.control_observed);
        if g.observed_unknown {
            format!("guardrail sample unknown/{} {} not reached", g.required_per_arm, g.unit)
        } else if min_obs < g.required_per_arm {
            format!("guardrail sample {min_obs}/{} not reached", g.required_per_arm)
        } else {
            format!("guardrails reached ({min_obs}/{} {})", g.required_per_arm, g.unit)
        }
    });

    match (gate_clause, review_clause) {
        (Some(gate), Some(rev)) => format!("; {gate}; {rev}"),
        (Some(gate), None) => format!("; {gate}"),
        (None, Some(rev)) => format!("; {rev}"),
        (None, None) => String::new(),
    }
}

fn format_effect_clause(metric: HeadlineMetric<'_>, delta: f64, low: f64, high: f64, usd_delta: Option<f64>) -> String {
    let phrase = metric.phrase();
    let unit_noun = metric.unit_noun();
    let usd_prefix = usd_delta
        .map(|u| format!("{}, ", format_usd_delta(u, unit_noun)))
        .unwrap_or_default();
    let interval_str = if high < 0.0 {
        format!(
            "95% interval {}–{} fewer",
            format_compact_tokens(-high),
            format_compact_tokens(-low)
        )
    } else if low > 0.0 {
        format!(
            "95% interval {}–{} more",
            format_compact_tokens(low),
            format_compact_tokens(high)
        )
    } else {
        format!(
            "95% interval {} fewer to {} more, includes zero",
            format_compact_tokens(-low),
            format_compact_tokens(high)
        )
    };
    if delta < 0.0 {
        format!(
            "Treatment used {} fewer tokens {phrase} ({usd_prefix}{interval_str})",
            format_compact_tokens(-delta)
        )
    } else if delta > 0.0 {
        format!(
            "Treatment used {} more tokens {phrase} ({usd_prefix}{interval_str})",
            format_compact_tokens(delta)
        )
    } else {
        format!("Treatment and control averaged the same tokens {phrase} ({usd_prefix}{interval_str})")
    }
}

fn summarize(t: &Sample, c: &Sample, metric: HeadlineMetric<'_>, context: &VerdictContext) -> ExperimentVerdict {
    use ExperimentVerdictState::*;
    let legacy = context.legacy_rules;
    let metric_label = metric.label();
    let metric_phrase = metric.phrase();
    let treatment = t.mean();
    let control = c.mean();
    let treatment_units = t.units(metric.is_per_run());
    let control_units = c.units(metric.is_per_run());
    let incomplete = if legacy {
        t.incomplete() + c.incomplete() + u64::from(t.classes.classes_differ(&c.classes))
    } else {
        treatment_units.left_out + control_units.left_out
    };
    let cache_writes = if legacy {
        CacheWriteComparison::AllTokens
    } else {
        compare_cache_writes(&t.writes, &c.writes)
    };
    let minimum = MIN_COMPARABLE_FAMILIES_PER_ARM;
    let t_comp = t.comparison_families;
    let c_comp = c.comparison_families;
    let t_meas = t.families.len() as u64;
    let c_meas = c.families.len() as u64;
    let too_early_explanation = {
        let counts = if t_comp == t_meas && c_comp == c_meas {
            format!("currently {t_meas}/{minimum} treatment, {c_meas}/{minimum} control")
        } else {
            format!(
                "treatment {t_comp}/{minimum} comparison, {t_meas}/{minimum} measured; control {c_comp}/{minimum} comparison, {c_meas}/{minimum} measured"
            )
        };
        let incomplete_note = if incomplete > 0 {
            "; incomplete token coverage so far"
        } else {
            ""
        };
        let guardrail_clause = format_guardrail_clause(context);
        format!(
            "Need at least {minimum} comparison and {minimum} measured families per arm for tokens {metric_phrase} ({counts}){incomplete_note}{guardrail_clause}."
        )
    };
    let mut result = ExperimentVerdict::builder()
        .state(TooEarly)
        .metric(metric_label)
        .maybe_treatment(treatment)
        .maybe_control(control)
        .treatment_measured_families(t_meas)
        .control_measured_families(c_meas)
        .detail(format!("Need at least {MIN_COMPARABLE_FAMILIES_PER_ARM} comparison families and {MIN_COMPARABLE_FAMILIES_PER_ARM} measured families per arm."))
        .explanation(too_early_explanation)
        .build();
    let enough_measured = t_meas.min(c_meas) >= minimum;
    // With enough families but too few of them measured because data is
    // missing, waiting longer is not the answer, so say what is wrong.
    let measured_short_by_gaps =
        !legacy && !enough_measured && (treatment_units.too_much_left_out() || control_units.too_much_left_out());
    if t_comp.min(c_comp) < minimum || (!enough_measured && !measured_short_by_gaps) {
        if incomplete > 0 {
            result.detail = format!("{} {}", result.detail, incomplete_so_far(t, c));
        }
        return result;
    }
    // Approximate, pointwise normal interval, not a sequential stopping rule.
    let interval = match (treatment, control) {
        (Some(t_mean), Some(c_mean)) if t_meas.min(c_meas) >= 2 => {
            let delta = t_mean - c_mean;
            let radius = 1.96 * (t.variance(t_mean) + c.variance(c_mean)).sqrt();
            Some(Interval {
                delta,
                low: delta - radius,
                high: delta + radius,
                control: c_mean,
            })
        }
        _ => None,
    };
    let guardrail_clause = format_guardrail_clause(context);
    let effect = interval.map(|i| {
        let usd_delta = t
            .usd_mean(metric.is_per_run())
            .zip(c.usd_mean(metric.is_per_run()))
            .filter(|_| cache_writes == CacheWriteComparison::AllTokens)
            .map(|(tm, cm)| tm - cm);
        format_effect_clause(metric, i.delta, i.low, i.high, usd_delta)
    });
    result.delta = interval.map(|i| i.delta);
    result.interval_low = interval.map(|i| i.low);
    result.interval_high = interval.map(|i| i.high);
    let direction = match interval {
        Some(i) if i.high < 0.0 => Promising,
        Some(i) if i.low > 0.0 => NotPromising,
        _ => NoClearDifference,
    };
    const INTERVAL_NOTE: &str = "Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.";

    if legacy {
        let Some(i) = interval else {
            return result;
        };
        let incomparable = t.classes.classes_differ(&c.classes);
        let ratio_warning = context.ratio_warning;
        result.state = if ratio_warning || incomplete > 0 || i.low == i.high {
            NoClearDifference
        } else {
            direction
        };
        result.detail = match (
            ratio_warning.then_some("Sample-ratio mismatch; resolve sample health before interpreting the signal."),
            incomplete > 0,
        ) {
            (Some(message), true) => format!("{message} {}", coverage_detail(t, c)),
            (Some(message), false) => message.into(),
            (None, true) => coverage_detail(t, c),
            (None, false) if i.low == i.high => {
                "No observed variation; uncertainty cannot be established from this sample.".into()
            }
            (None, false) => INTERVAL_NOTE.into(),
        };
        if incomparable {
            result
                .detail
                .push_str(" Arms report different token classes; coverage is not comparable.");
        }
        let effect = effect.unwrap_or_default();
        result.explanation = Some(if ratio_warning {
            let srm_detail = format_srm_detail(context);
            let cov_note = if incomplete > 0 {
                format!(
                    " with incomplete token coverage ({})",
                    coverage_summary(t, c, incomparable)
                )
            } else {
                String::new()
            };
            format!(
                "Sample-ratio mismatch ({srm_detail}) prevents interpreting tokens {metric_phrase}{cov_note}. Observed (not interpretable): {effect}{guardrail_clause}."
            )
        } else if incomplete > 0 {
            format!(
                "Incomplete token coverage ({}) prevents establishing a clear signal: {effect}{guardrail_clause}.",
                coverage_summary(t, c, incomparable)
            )
        } else if i.low == i.high {
            format!(
                "No observed token variation across {t_meas} treatment and {c_meas} control families for tokens {metric_phrase}: {effect}{guardrail_clause}."
            )
        } else {
            format!("{effect}{guardrail_clause}.")
        });
        return result;
    }

    let inputs = GuardInputs {
        ratio_warning: context.ratio_warning,
        treatment: treatment_units,
        control: control_units,
        cache_writes,
        treatment_unrecorded_share: t.writes.unrecorded_share(),
        control_unrecorded_share: c.writes.unrecorded_share(),
        interval,
    };
    let guards = verdict_guards::tripped(&inputs);
    result.caveats = verdict_guards::caveats(&inputs, &t.writes, &c.writes, metric.units());
    result.detail = INTERVAL_NOTE.into();
    if let Some(headline) = guards.first() {
        result.state = CannotTell;
        result.cannot_tell_reason = Some(headline.reason().to_owned());
        let sample_ratio = format_srm_detail(context);
        let mut explanation: Vec<String> = guards
            .iter()
            .map(|guard| verdict_guards::sentence(*guard, &inputs, &sample_ratio, metric.units()))
            .collect();
        if let Some(effect) = effect {
            explanation.push(format!("Measured, but not a verdict: {effect}{guardrail_clause}."));
        }
        result.explanation = Some(explanation.join(" "));
    } else if let Some(effect) = effect {
        result.state = direction;
        result.explanation = Some(format!("{effect}{guardrail_clause}."));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observations(offset: f64, n: usize) -> Sample {
        Sample {
            families: (0..n).map(|i| (offset + i as f64, 1.0)).collect(),
            comparison_families: n as u64,
            ..Default::default()
        }
    }

    #[test]
    fn verdict_states_follow_sample_gate_and_interval() {
        use ExperimentVerdictState::*;
        for (t, c, expected) in [
            (observations(10.0, 14), observations(100.0, 30), TooEarly),
            (observations(10.0, 30), observations(10.0, 30), NoClearDifference),
            (observations(10.0, 30), observations(100.0, 30), Promising),
            (observations(100.0, 30), observations(10.0, 30), NotPromising),
        ] {
            let verdict = summarize(
                &t,
                &c,
                HeadlineMetric::TokensPerMergedFamily,
                &VerdictContext::default(),
            );
            assert_eq!(verdict.state, expected);
            if expected == TooEarly {
                assert!(verdict.delta.is_none());
            } else {
                let delta = verdict.delta.unwrap();
                assert!(verdict.interval_low.unwrap() < delta);
                assert!(verdict.interval_high.unwrap() > delta);
            }
        }
    }

    #[test]
    fn repeated_runs_do_not_manufacture_independent_samples() {
        let mut t = observations(10.0, 14);
        t.comparison_families = 40;
        for value in &mut t.families {
            value.0 *= 100.0;
            value.1 *= 100.0;
        }
        let verdict = summarize(
            &t,
            &observations(100.0, 40),
            HeadlineMetric::TokensPerMergedFamily,
            &VerdictContext::default(),
        );
        assert_eq!(verdict.state, ExperimentVerdictState::TooEarly);
    }

    #[test]
    fn interval_uses_family_variation_even_with_many_runs() {
        let t = observations(10.0, 30);
        let c = observations(100.0, 30);
        let before = summarize(
            &t,
            &c,
            HeadlineMetric::TokensPerMergedFamily,
            &VerdictContext::default(),
        );
        let mut repeated = observations(10.0, 30);
        for value in &mut repeated.families {
            value.0 *= 100.0;
            value.1 *= 100.0;
        }
        let after = summarize(
            &repeated,
            &c,
            HeadlineMetric::TokensPerMergedFamily,
            &VerdictContext::default(),
        );
        assert_eq!(before.interval_low, after.interval_low);
        assert_eq!(before.interval_high, after.interval_high);
        // Sample variance for 0..30 is 77.5; variance of each mean is 77.5/30.
        let radius = 1.96 * (2.0_f64 * 77.5 / 30.0).sqrt();
        assert!((before.interval_high.unwrap() - (-90.0 + radius)).abs() < 1e-10);
    }

    #[test]
    fn too_many_gaps_or_a_ratio_warning_cannot_tell() {
        let mut t = observations(10.0, 30);
        let c = observations(100.0, 30);
        let judge =
            |t: &Sample, context: &VerdictContext| summarize(t, &c, HeadlineMetric::TokensPerMergedFamily, context);
        let ratio = judge(
            &t,
            &VerdictContext {
                ratio_warning: true,
                ..Default::default()
            },
        );
        assert_eq!(ratio.state, ExperimentVerdictState::CannotTell);
        assert_eq!(
            ratio.cannot_tell_reason.as_deref(),
            Some("arm sizes do not match the configured split")
        );
        // Two of 32 treatment families are unmeasured: above the 5% tolerance.
        t.unmeasured_runs = 2;
        t.unmeasured_families = 2;
        let incomplete = judge(&t, &VerdictContext::default());
        assert_eq!(incomplete.state, ExperimentVerdictState::CannotTell);
        assert_eq!(
            incomplete.cannot_tell_reason.as_deref(),
            Some("too much token data is missing")
        );
        assert!(incomplete.delta.is_some() && incomplete.interval_low.is_some());
        let legacy = judge(
            &t,
            &VerdictContext {
                legacy_rules: true,
                ..Default::default()
            },
        );
        assert_eq!(legacy.state, ExperimentVerdictState::NoClearDifference);
        assert!(legacy.detail.contains("2 runs unmeasured/credit-billed"));
    }

    #[test]
    fn verdict_uses_primary_stage_family_totals_when_per_run_cost_moves_the_other_way() {
        use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};

        let staged_run = |id: String, stage: &str, tokens: i64| {
            CostRunRecord::builder()
                .run_id(id)
                .execution_id("execution")
                .work_item_id("item")
                .execution_kind("task_implementation")
                .execution_status("completed")
                .run_status("completed")
                .created_at_epoch_s(1)
                .pipeline_stage(stage)
                .input_tokens(tokens)
                .output_tokens(0)
                .cache_read_tokens(0)
                .cache_creation_tokens(0)
                .build()
        };
        let family = |arm: &str, root: String, runs| {
            FamilyOutcomeRecord::builder()
                .family_root(root)
                .first_driver("claude")
                .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
                .merged(true)
                .revisions(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(runs)
                .build()
        };

        let mut families = Vec::new();
        for arm in [TREATMENT, CONTROL] {
            for i in 0..15 {
                let runs = if arm == TREATMENT {
                    vec![staged_run(format!("{arm}-{i}-0"), "review_finding_revision", 100 + i)]
                } else {
                    vec![
                        staged_run(format!("{arm}-{i}-0"), "review_finding_revision", 60 + i),
                        staged_run(format!("{arm}-{i}-1"), "review_finding_revision", 60 + i),
                    ]
                };
                families.push(family(arm, format!("{arm}-{i}"), runs));
            }
            // A fully measured family that ran no review-finding revision is
            // zero in the primary-stage per-finished-family outcome.
            families.push(family(
                arm,
                format!("{arm}-zero-stage"),
                vec![staged_run(format!("{arm}-zero"), "filed_work", 500)],
            ));
        }
        let options = ExperimentOutcomesOptions {
            experiment: Some("revision_gate_bar"),
            primary_stage: Some("review_finding_revision"),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&families, &options);
        let verdict = report.health.as_ref().unwrap().overall.verdict.clone().unwrap();
        let stage_mean = |arm: usize| {
            report.arms[arm]
                .outcomes
                .stage_tokens
                .iter()
                .find(|entry| entry.stage == "review_finding_revision")
                .unwrap()
                .mean_tokens_per_merged_family
                .unwrap()
        };
        let run_mean = |arm: usize| {
            report.arms[arm]
                .outcomes
                .affected_stage_runs
                .as_ref()
                .unwrap()
                .mean_tokens_per_run
                .unwrap()
        };

        // Fewer treated runs raise tokens/run while lowering the primary
        // stage's total per finished family. The headline follows the latter.
        assert!(run_mean(0) > run_mean(1));
        assert!(stage_mean(0) < stage_mean(1));
        assert_eq!(
            verdict.metric,
            "review finding revision · mean tokens / finished family"
        );
        assert!((verdict.treatment.unwrap() - stage_mean(0)).abs() < 1e-8);
        assert!((verdict.control.unwrap() - stage_mean(1)).abs() < 1e-8);
        assert!((verdict.delta.unwrap() - (stage_mean(0) - stage_mean(1))).abs() < 1e-8);
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment_measured_families, 16);
        assert_eq!(verdict.control_measured_families, 16);
    }

    #[test]
    fn post_merge_stages_keep_the_per_run_headline() {
        use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};

        let run = |tokens| {
            CostRunRecord::builder()
                .run_id("post-merge")
                .execution_id("execution")
                .work_item_id("item")
                .execution_kind("pr_review")
                .execution_status("completed")
                .run_status("completed")
                .created_at_epoch_s(1)
                .pipeline_stage("post_merge_review")
                .input_tokens(tokens)
                .output_tokens(0)
                .cache_read_tokens(0)
                .cache_creation_tokens(0)
                .build()
        };
        let family = |arm: &str, tokens| {
            FamilyOutcomeRecord::builder()
                .family_root(arm)
                .first_driver("claude")
                .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
                .merged(true)
                .revisions(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(Vec::new())
                .post_merge_runs(vec![run(tokens)])
                .build()
        };
        let options = ExperimentOutcomesOptions {
            experiment: Some("post_merge_review_sonnet"),
            primary_stage: Some("post_merge_review"),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(
            &[family(TREATMENT, 100), family(CONTROL, 200)],
            &options,
        );
        let verdict = report.health.unwrap().overall.verdict.unwrap();
        assert_eq!(verdict.metric, "post merge review · mean tokens / run");
        assert_eq!(verdict.treatment, Some(100.0));
        assert_eq!(verdict.control, Some(200.0));
    }

    #[test]
    fn report_verdict_matches_stage_table_and_excludes_inapplicable_families() {
        use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};
        let mut families = Vec::new();
        for (arm, offset) in [(TREATMENT, 10_000), (CONTROL, 100_000)] {
            for i in 0..30 {
                let runs = (0..=i % 3)
                    .map(|j| {
                        CostRunRecord::builder()
                            .run_id(format!("run-{i}-{j}"))
                            .execution_id("execution")
                            .work_item_id("item")
                            .execution_kind("task_implementation")
                            .execution_status("completed")
                            .run_status("completed")
                            .created_at_epoch_s(1)
                            .input_tokens(offset + i * 100)
                            .output_tokens(0)
                            .cache_read_tokens(0)
                            .cache_creation_tokens(0)
                            .build()
                    })
                    .collect();
                families.push(
                    FamilyOutcomeRecord::builder()
                        .family_root(format!("{arm}-{i}"))
                        .first_driver("claude")
                        .launch_arms(vec![RecordedLaunchArm::Arm(arm.into())])
                        .merged(true)
                        .revisions(0)
                        .review_batches(0)
                        .findings(0)
                        .followups(0)
                        .runs(runs)
                        .build(),
                );
            }
        }
        let mut inapplicable = families[0].clone();
        inapplicable.first_driver = Some("agy".into());
        families.push(inapplicable);
        let mut excluded = families[0].clone();
        excluded.exclusion = Some("no_pr".into());
        families.push(excluded);
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("filed_work"),
            applicable_drivers: Some(&["claude"]),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&families, &options);
        let health = report.health.unwrap();
        assert_eq!(
            health.overall.arms[0].comparison_projection.observed,
            report.arms[0].outcomes.families
        );
        let verdict = health.overall.verdict.unwrap();
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment_measured_families, 30);
        assert_eq!(verdict.metric, "filed work · mean tokens / finished family");
        let t = report.arms[0]
            .outcomes
            .stage_tokens
            .iter()
            .find(|entry| entry.stage == "filed_work")
            .unwrap()
            .mean_tokens_per_merged_family
            .unwrap();
        let c = report.arms[1]
            .outcomes
            .stage_tokens
            .iter()
            .find(|entry| entry.stage == "filed_work")
            .unwrap()
            .mean_tokens_per_merged_family
            .unwrap();
        assert!((verdict.treatment.unwrap() - t).abs() < 1e-8);
        assert!((verdict.delta.unwrap() - (t - c)).abs() < 1e-8);
        assert!(verdict.interval_high.unwrap() < 0.0);
        families[0].runs[0].output_tokens = None;
        let partial = super::super::build_experiment_outcomes_with_options(&families, &options);
        let partial_verdict = partial.health.unwrap().overall.verdict.unwrap();
        assert_eq!(partial_verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(partial_verdict.treatment_measured_families, 29);
        assert_eq!(
            partial_verdict.caveats,
            ["Left out for missing or partial token data: 1 of 30 treatment and 0 of 30 control families."]
        );
        let legacy = ExperimentOutcomesOptions {
            legacy_verdict_rules: true,
            ..options.clone()
        };
        let legacy_report = super::super::build_experiment_outcomes_with_options(&families, &legacy);
        let legacy_verdict = legacy_report.health.unwrap().overall.verdict.unwrap();
        assert_eq!(legacy_verdict.state, ExperimentVerdictState::NoClearDifference);
        assert!(legacy_verdict.detail.contains("Incomplete token coverage"));
        assert!(legacy_verdict.detail.contains("1 run partially measured"));
        assert_eq!(legacy_verdict.treatment, verdict.treatment);
    }

    fn claude_run(id: impl Into<String>, stage: &str, tokens: i64) -> boss_engine_storage_values::CostRunRecord {
        boss_engine_storage_values::CostRunRecord::builder()
            .run_id(id)
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .pipeline_stage(stage)
            .input_tokens(tokens)
            .output_tokens(0)
            .cache_read_tokens(0)
            .cache_creation_tokens(0)
            .build()
    }

    fn agy_run(id: impl Into<String>, stage: &str, tokens: i64) -> boss_engine_storage_values::CostRunRecord {
        boss_engine_storage_values::CostRunRecord::builder()
            .run_id(id)
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .pipeline_stage(stage)
            .driver("agy")
            .input_tokens(tokens)
            .output_tokens(0)
            .cache_read_tokens(0)
            .build()
    }

    fn enrolled_family(
        arm: &str,
        root: impl Into<String>,
        driver: &str,
        runs: Vec<boss_engine_storage_values::CostRunRecord>,
    ) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root(root)
            .first_driver(driver)
            .launch_arms(vec![boss_engine_storage_values::RecordedLaunchArm::Arm(arm.into())])
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(runs)
            .build()
    }

    #[test]
    fn structurally_absent_token_classes_do_not_withhold_a_directional_call() {
        let mut t = observations(10.0, 30);
        let mut c = observations(100.0, 30);
        for sample in [&mut t, &mut c] {
            let measured = measure_run(&agy_run("run", "implementation", 10)).unwrap();
            sample.note_coverage(measured.present, measured.missing);
        }
        let verdict = summarize(
            &t,
            &c,
            HeadlineMetric::TokensPerMergedFamily,
            &VerdictContext::default(),
        );
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert!(!verdict.detail.contains("Incomplete token coverage"));
    }

    /// 40 families an arm. The first `partial` treatment families lack a token
    /// class their driver reports.
    fn verdict_with_partial_families(treatment_tokens: i64, partial: usize) -> ExperimentVerdict {
        let mut families = Vec::new();
        for (arm, offset) in [(TREATMENT, treatment_tokens), (CONTROL, 100_000)] {
            for i in 0..40 {
                let mut run = claude_run(format!("{arm}-{i}"), "filed_work", offset + (i % 2) as i64 * 100);
                if arm == TREATMENT && i < partial {
                    run.cache_creation_tokens = None;
                }
                families.push(enrolled_family(arm, format!("{arm}-{i}"), "claude", vec![run]));
            }
        }
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("filed_work"),
            ..Default::default()
        };
        super::super::build_experiment_outcomes_with_options(&families, &options)
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
    }

    #[test]
    fn partial_families_are_left_out_up_to_five_percent_of_an_arm() {
        assert!(verdict_with_partial_families(10_000, 0).caveats.is_empty());
        for left_out in [1, 2] {
            let verdict = verdict_with_partial_families(10_000, left_out);
            assert_eq!(verdict.state, ExperimentVerdictState::Promising);
            assert_eq!(verdict.treatment_measured_families, 40 - left_out as u64);
            assert_eq!(
                verdict.caveats,
                [format!(
                    "Left out for missing or partial token data: {left_out} of 40 treatment and 0 of 40 control families."
                )]
            );
        }
        let above = verdict_with_partial_families(10_000, 3);
        assert_eq!(above.state, ExperimentVerdictState::CannotTell);
        assert_eq!(
            above.cannot_tell_reason.as_deref(),
            Some("too much token data is missing")
        );
    }

    #[test]
    fn uneven_gaps_cannot_tell_a_difference_they_could_explain() {
        // About 4% fewer tokens, with 5% of the treatment arm left out.
        assert_eq!(
            verdict_with_partial_families(96_000, 0).state,
            ExperimentVerdictState::Promising
        );
        let uneven = verdict_with_partial_families(96_000, 2);
        assert_eq!(uneven.state, ExperimentVerdictState::CannotTell);
        assert_eq!(
            uneven.cannot_tell_reason.as_deref(),
            Some("missing token data could explain the difference")
        );
        assert!(uneven.interval_high.unwrap() < 0.0);
    }

    /// An arm of `n` one-run families: `high_count` of them use `high` tokens
    /// and the rest one token, which sets the arm's mean and spread.
    fn skewed_arm(arm: &str, driver: &str, n: usize, high_count: usize, high: i64) -> Vec<FamilyOutcomeRecord> {
        (0..n)
            .map(|i| {
                let tokens = if i < high_count { high } else { 1 };
                let mut run = claude_run(format!("{arm}-{i}"), "filed_work", tokens);
                run.driver = Some(driver.to_owned());
                // Codex records no cache writes; its input already holds them.
                run.cache_creation_tokens = (driver == "claude").then_some(0);
                enrolled_family(arm, format!("{arm}-{i}"), driver, vec![run])
            })
            .collect()
    }

    /// Verdicts under the old and the current rules, plus the difference and its
    /// interval radius as shares of the control mean.
    fn old_and_new(families: &[FamilyOutcomeRecord]) -> (ExperimentVerdict, ExperimentVerdict, f64, f64) {
        let judge = |legacy_verdict_rules| {
            let options = ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                legacy_verdict_rules,
                ..Default::default()
            };
            super::super::build_experiment_outcomes_with_options(families, &options)
                .health
                .unwrap()
                .overall
                .verdict
                .unwrap()
        };
        let (old, new) = (judge(true), judge(false));
        let control = new.control.unwrap();
        let effect = new.delta.unwrap() / control;
        let radius = (new.interval_high.unwrap() - new.interval_low.unwrap()) / 2.0 / control;
        (old, new, effect, radius)
    }

    #[test]
    fn a_large_sample_with_one_unmeasured_run_reads_its_difference() {
        // 122 and 108 measured families, about 43% fewer tokens, give or take 36%.
        let mut families = skewed_arm(TREATMENT, "claude", 122, 32, 217_300);
        families.extend(skewed_arm(CONTROL, "claude", 108, 28, 385_700));
        let mut unmeasured = claude_run("unmeasured", "filed_work", 0);
        unmeasured.input_tokens = None;
        unmeasured.output_tokens = None;
        unmeasured.cache_read_tokens = None;
        unmeasured.cache_creation_tokens = None;
        families.push(enrolled_family(TREATMENT, "unmeasured", "claude", vec![unmeasured]));

        let (old, new, effect, radius) = old_and_new(&families);
        assert!((effect + 0.43).abs() < 0.01, "{effect}");
        assert!((radius - 0.36).abs() < 0.01, "{radius}");
        assert_eq!(old.state, ExperimentVerdictState::NoClearDifference);
        assert_eq!(new.state, ExperimentVerdictState::Promising);
        assert_eq!(
            new.caveats,
            ["Left out for missing or partial token data: 1 of 123 treatment and 0 of 108 control families."]
        );
    }

    #[test]
    fn a_provider_that_counts_cache_writes_in_input_does_not_hide_a_difference() {
        // 38 and 43 families, about 73% fewer tokens, give or take 31%.
        let mut families = skewed_arm(TREATMENT, "claude", 38, 19, 54_000);
        families.extend(skewed_arm(CONTROL, "codex", 43, 22, 195_450));

        let (old, new, effect, radius) = old_and_new(&families);
        assert!((effect + 0.73).abs() < 0.01, "{effect}");
        assert!((radius - 0.31).abs() < 0.01, "{radius}");
        assert_eq!(old.state, ExperimentVerdictState::NoClearDifference);
        assert_eq!(new.state, ExperimentVerdictState::Promising);
    }

    #[test]
    fn agy_families_that_never_report_cache_creation_still_get_a_directional_verdict() {
        let mut families = Vec::new();
        for (arm, offset) in [(TREATMENT, 10_000), (CONTROL, 100_000)] {
            for i in 0..15 {
                families.push(enrolled_family(
                    arm,
                    format!("{arm}-{i}"),
                    "agy",
                    vec![agy_run(format!("{arm}-{i}"), "filed_work", offset + i * 100)],
                ));
            }
        }
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("filed_work"),
            applicable_drivers: Some(&["agy"]),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&families, &options);
        let health = report.health.unwrap();
        let verdict = health.overall.verdict.unwrap();
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment_measured_families, 15);
        assert_eq!(verdict.control_measured_families, 15);
        assert!(!verdict.detail.contains("Incomplete token coverage"));
        let agy = health
            .by_driver
            .iter()
            .find(|cohort| cohort.driver.as_deref() == Some("agy"))
            .unwrap();
        assert_eq!(agy.verdict.as_ref().unwrap().state, ExperimentVerdictState::Promising);
    }

    #[test]
    fn an_agy_pre_merge_review_run_does_not_block_a_review_finding_revision_verdict() {
        let mut families = Vec::new();
        for (arm, offset) in [(TREATMENT, 10_000), (CONTROL, 100_000)] {
            for i in 0..15 {
                families.push(enrolled_family(
                    arm,
                    format!("{arm}-{i}"),
                    "claude",
                    vec![claude_run(
                        format!("{arm}-{i}"),
                        "review_finding_revision",
                        offset + i * 100,
                    )],
                ));
            }
        }
        families[0].runs.push(agy_run("agy-pre-merge", "pre_merge_review", 50));
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("review_finding_revision"),
            applicable_drivers: Some(&["claude"]),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&families, &options);
        let verdict = report.health.unwrap().overall.verdict.unwrap();
        assert_eq!(
            verdict.metric,
            "review finding revision · mean tokens / finished family"
        );
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment_measured_families, 15);
        assert!(!verdict.detail.contains("Incomplete token coverage"));
    }

    #[test]
    fn mixed_drivers_support_stage_and_whole_family_verdicts() {
        for within_family in [false, true] {
            let mut families = Vec::new();
            for (arm, offset) in [(TREATMENT, 10_000), (CONTROL, 100_000)] {
                // Slightly different mixes are normal in randomized arms.
                for i in 0..31 {
                    let mut runs = vec![if i < 15 + i64::from(arm == TREATMENT) {
                        claude_run(format!("{arm}-{i}"), "filed_work", offset + i * 100)
                    } else {
                        agy_run(format!("{arm}-{i}"), "filed_work", offset + i * 100)
                    }];
                    if within_family {
                        runs.push(claude_run(format!("{arm}-{i}-claude"), "filed_work", offset));
                        runs.push(agy_run(format!("{arm}-{i}-agy"), "filed_work", offset));
                    }
                    families.push(enrolled_family(arm, format!("{arm}-{i}"), "claude", runs));
                }
            }
            for primary_stage in [Some("filed_work"), None] {
                let options = ExperimentOutcomesOptions {
                    experiment: Some("example"),
                    primary_stage,
                    ..Default::default()
                };
                let report = super::super::build_experiment_outcomes_with_options(&families, &options);
                assert_eq!(
                    report.health.as_ref().unwrap().overall.verdict.as_ref().unwrap().state,
                    ExperimentVerdictState::Promising
                );
                assert_eq!(
                    report.health.unwrap().by_driver[0].verdict.as_ref().unwrap().state,
                    ExperimentVerdictState::Promising
                );
            }
        }
    }

    /// 30 families an arm, each one run on the arm's driver.
    fn verdict_across_drivers(treatment_driver: &str, control_driver: &str) -> ExperimentVerdict {
        let mut families = Vec::new();
        for (arm, driver, offset) in [
            (TREATMENT, treatment_driver, 10_000),
            (CONTROL, control_driver, 100_000),
        ] {
            for i in 0..30 {
                let mut run = claude_run(format!("{arm}-{i}"), "filed_work", offset + i * 100);
                run.driver = Some(driver.to_owned());
                // Only Claude reports cache writes, here 50k a run.
                run.cache_creation_tokens = (driver == "claude").then_some(50_000);
                families.push(enrolled_family(arm, format!("{arm}-{i}"), driver, vec![run]));
            }
        }
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            ..Default::default()
        };
        super::super::build_experiment_outcomes_with_options(&families, &options)
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
    }

    #[test]
    fn writes_counted_inside_input_compare_with_writes_reported_separately() {
        let verdict = verdict_across_drivers("claude", "codex");
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        // The treatment total keeps its 50k of writes.
        assert_eq!(verdict.treatment, Some(61_450.0));
        assert_eq!(
            verdict.caveats,
            [
                "Only one arm reports cache writes as their own class; the other arm's input already includes them, so all tokens are compared."
            ]
        );
    }

    #[test]
    fn writes_recorded_nowhere_in_one_arm_come_out_of_both() {
        let verdict = verdict_across_drivers("claude", boss_protocol::DRIVER_SLUG_AGY_3P);
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment, Some(11_450.0));
        assert!(
            verdict.caveats[0].starts_with("Cache writes are left out of both arms"),
            "{:?}",
            verdict.caveats
        );
    }

    #[test]
    fn no_fair_cache_write_comparison_cannot_tell() {
        let verdict = verdict_across_drivers(boss_protocol::DRIVER_SLUG_AGY_3P, "codex");
        assert_eq!(verdict.state, ExperimentVerdictState::CannotTell);
        assert_eq!(
            verdict.cannot_tell_reason.as_deref(),
            Some("cache writes cannot be compared between the arms")
        );
        assert!(verdict.delta.is_some());
    }

    /// `unrecorded_per_family` of `runs_per_family` treatment runs omit writes
    /// (agy-3p); the rest are Codex with writes already in input. Control is
    /// Claude reporting the same true total, writes separate.
    fn omitted_write_families(
        n_families: usize,
        runs_per_family: usize,
        unrecorded_families: usize,
        unrecorded_per_family: usize,
    ) -> Vec<FamilyOutcomeRecord> {
        let mut families = Vec::new();
        for i in 0..n_families {
            let bump = (i % 5) as i64;
            let mut runs = Vec::new();
            for r in 0..runs_per_family {
                let mut run = claude_run(format!("t-{i}-{r}"), "filed_work", 200 + bump);
                if i < unrecorded_families && r < unrecorded_per_family {
                    run.driver = Some(boss_protocol::DRIVER_SLUG_AGY_3P.to_owned());
                    run.input_tokens = Some(100 + bump);
                    run.cache_creation_tokens = None;
                } else {
                    run.driver = Some("codex".to_owned());
                    run.input_tokens = Some(200 + bump);
                    run.cache_creation_tokens = None;
                }
                runs.push(run);
            }
            families.push(enrolled_family(TREATMENT, format!("t-{i}"), "codex", runs));
        }
        for i in 0..n_families {
            let bump = (i % 5) as i64;
            let mut runs = Vec::new();
            for r in 0..runs_per_family {
                let mut run = claude_run(format!("c-{i}-{r}"), "filed_work", 200 + bump);
                run.driver = Some("claude".to_owned());
                run.input_tokens = Some(100 + bump);
                run.cache_creation_tokens = Some(100);
                runs.push(run);
            }
            families.push(enrolled_family(CONTROL, format!("c-{i}"), "claude", runs));
        }
        families
    }

    fn omitted_write_verdict(
        n_families: usize,
        runs_per_family: usize,
        unrecorded_families: usize,
        unrecorded_per_family: usize,
    ) -> ExperimentVerdict {
        let families = omitted_write_families(n_families, runs_per_family, unrecorded_families, unrecorded_per_family);
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("filed_work"),
            ..Default::default()
        };
        super::super::build_experiment_outcomes_with_options(&families, &options)
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
    }

    #[test]
    fn omitted_writes_within_five_percent_cannot_make_a_promising_headline() {
        // 200 one-run families: 5% (10) and 4% (8) agy-3p runs whose omitted
        // writes are the whole mean gap against Claude.
        for unrecorded in [10, 8] {
            let verdict = omitted_write_verdict(200, 1, unrecorded, 1);
            assert_eq!(
                verdict.state,
                ExperimentVerdictState::CannotTell,
                "unrecorded={unrecorded} {verdict:?}"
            );
            assert_eq!(
                verdict.cannot_tell_reason.as_deref(),
                Some("cache writes cannot be compared between the arms")
            );
            assert!(verdict.interval_high.unwrap() < 0.0, "{verdict:?}");
        }
    }

    #[test]
    fn historical_codex_zero_and_current_none_are_not_a_removed_write_comparison() {
        for placeholder in [Some(0), None] {
            let mut families = Vec::new();
            for (arm, driver, offset, writes) in [
                (TREATMENT, "codex", 10_000, placeholder),
                (CONTROL, boss_protocol::DRIVER_SLUG_AGY_3P, 100_000, None),
            ] {
                for i in 0..30 {
                    let mut run = claude_run(format!("{arm}-{i}"), "filed_work", offset + i as i64 * 100);
                    run.driver = Some(driver.to_owned());
                    run.cache_creation_tokens = writes;
                    families.push(enrolled_family(arm, format!("{arm}-{i}"), driver, vec![run]));
                }
            }
            let options = ExperimentOutcomesOptions {
                experiment: Some("example"),
                ..Default::default()
            };
            let verdict = super::super::build_experiment_outcomes_with_options(&families, &options)
                .health
                .unwrap()
                .overall
                .verdict
                .unwrap();
            assert_eq!(verdict.state, ExperimentVerdictState::CannotTell, "{placeholder:?}");
            assert!(
                !verdict
                    .caveats
                    .iter()
                    .any(|caveat| caveat.starts_with("Cache writes are left out of both arms")),
                "{placeholder:?} {:?}",
                verdict.caveats
            );
        }
    }

    #[test]
    fn stage_verdict_explains_its_different_population_from_stage_table() {
        let mut families = Vec::new();
        for (arm, offset) in [(TREATMENT, 10_000), (CONTROL, 100_000)] {
            for i in 0..16 {
                families.push(enrolled_family(
                    arm,
                    format!("{arm}-{i}"),
                    "claude",
                    vec![claude_run(format!("{arm}-{i}"), "filed_work", offset + i * 100)],
                ));
            }
        }
        let mut unmeasured = claude_run("unmeasured-review", "pre_merge_review", 0);
        unmeasured.input_tokens = None;
        unmeasured.output_tokens = None;
        unmeasured.cache_read_tokens = None;
        unmeasured.cache_creation_tokens = None;
        families[0].runs.push(unmeasured);
        let options = ExperimentOutcomesOptions {
            experiment: Some("example"),
            primary_stage: Some("filed_work"),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(&families, &options);
        let verdict = report.health.unwrap().overall.verdict.unwrap();
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        assert_eq!(verdict.treatment_measured_families, 16);
        assert_eq!(verdict.treatment, Some(10_750.0));
        let table = &report.arms[0].outcomes;
        assert_eq!(
            table
                .stage_tokens
                .iter()
                .find(|row| row.stage == "filed_work")
                .unwrap()
                .mean_tokens_per_merged_family,
            Some(10_800.0)
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("means and family counts can therefore differ"))
        );
    }
    #[test]
    fn headline_metric_follows_the_stage_being_measured_not_the_registry_focus() {
        let family = |arm: &str, tokens| {
            let mut record = enrolled_family(
                arm,
                arm,
                "claude",
                vec![claude_run(format!("{arm}-filed"), "filed_work", 500)],
            );
            record.post_merge_runs = vec![
                boss_engine_storage_values::CostRunRecord::builder()
                    .run_id(format!("{arm}-post"))
                    .execution_id("execution")
                    .work_item_id("item")
                    .execution_kind("pr_review")
                    .execution_status("completed")
                    .run_status("completed")
                    .created_at_epoch_s(1)
                    .pipeline_stage("post_merge_review")
                    .input_tokens(tokens)
                    .output_tokens(0)
                    .cache_read_tokens(0)
                    .cache_creation_tokens(0)
                    .build(),
            ];
            record
        };
        let options = ExperimentOutcomesOptions {
            experiment: Some("slim_worker_brief"),
            primary_stage: Some("post_merge_review"),
            ..Default::default()
        };
        let report = super::super::build_experiment_outcomes_with_options(
            &[family(TREATMENT, 100), family(CONTROL, 200)],
            &options,
        );
        let verdict = report.health.unwrap().overall.verdict.unwrap();
        assert_eq!(verdict.metric, "post merge review · mean tokens / run");
        assert_eq!(verdict.treatment, Some(100.0));
        assert_eq!(verdict.control, Some(200.0));
    }

    #[test]
    fn explanation_states_promising_effect_usd_interval_guardrail_and_review_cycles() {
        let mut t = observations(100_000.0, 40);
        t.priced_usd = vec![(0.30, 1.0); 40];
        t.priced_runs = 40;
        t.merged_families = 40;
        let mut c = observations(300_000.0, 40);
        c.priced_usd = vec![(0.90, 1.0); 40];
        c.priced_runs = 40;
        c.merged_families = 40;
        let ctx = VerdictContext {
            guardrail: Some(GuardrailCheck {
                unit: "qualifying events".into(),
                required_per_arm: 40,
                treatment_observed: 40,
                control_observed: 40,
                observed_unknown: false,
            }),
            review_batches: Some(ReviewBatchesCheck {
                treatment_per_pr: 1.0,
                control_per_pr: 1.2,
            }),
            ..Default::default()
        };
        let verdict = summarize(&t, &c, HeadlineMetric::StagePerRun("post_merge_review"), &ctx);
        assert_eq!(verdict.state, ExperimentVerdictState::Promising);
        let explanation = verdict.explanation.expect("explanation");
        assert!(
            explanation.contains("200k fewer tokens per post merge review run"),
            "{explanation}"
        );
        assert!(explanation.contains("≈$0.60/run less"), "{explanation}");
        assert!(explanation.contains("95% interval"), "{explanation}");
        assert!(
            explanation.contains(
                "guardrails reached (40/40 qualifying events); review batches/PR -0.20 (treatment 1.00 vs control 1.20)"
            ),
            "{explanation}"
        );
    }

    #[test]
    fn explanation_states_unmet_criteria_for_no_clear_difference_and_too_early() {
        let t_early = observations(10_000.0, 8);
        let c_early = observations(20_000.0, 6);
        let early = summarize(
            &t_early,
            &c_early,
            HeadlineMetric::StagePerFinishedFamily("filed_work"),
            &VerdictContext::default(),
        );
        assert_eq!(early.state, ExperimentVerdictState::TooEarly);
        let early_exp = early.explanation.expect("early explanation");
        assert_eq!(
            early_exp,
            "Need at least 15 comparison and 15 measured families per arm for tokens per filed work finished family (currently 8/15 treatment, 6/15 control)."
        );

        let t_zero = observations(100_000.0, 30);
        let mut c_zero = observations(100_000.0, 30);
        c_zero.families[0].0 += 50_000.0;
        let ctx_guardrail = VerdictContext {
            guardrail: Some(GuardrailCheck {
                unit: "families".into(),
                required_per_arm: 40,
                treatment_observed: 30,
                control_observed: 30,
                observed_unknown: false,
            }),
            ..Default::default()
        };
        let zero_ci = summarize(
            &t_zero,
            &c_zero,
            HeadlineMetric::StagePerFinishedFamily("filed_work"),
            &ctx_guardrail,
        );
        assert_eq!(zero_ci.state, ExperimentVerdictState::NoClearDifference);
        let zero_exp = zero_ci.explanation.expect("zero_ci explanation");
        assert!(zero_exp.contains("includes zero"), "{zero_exp}");
        assert!(zero_exp.contains("guardrail sample 30/40 not reached"), "{zero_exp}");

        let ctx_srm = VerdictContext {
            ratio_warning: true,
            sample_ratio: Some(SampleRatioCheck {
                treatment_families: 40,
                control_families: 10,
                two_sided_p_value: Some(0.002),
                warning_p_value: 0.01,
            }),
            ..Default::default()
        };
        let srm = summarize(&t_zero, &c_zero, HeadlineMetric::TokensPerMergedFamily, &ctx_srm);
        assert_eq!(srm.state, ExperimentVerdictState::CannotTell);
        let srm_exp = srm.explanation.expect("srm explanation");
        assert!(srm_exp.contains("Arm sizes do not match"), "{srm_exp}");
        assert!(srm_exp.contains("40 treatment vs 10 control"), "{srm_exp}");
        assert!(srm_exp.contains("p=0.002 < 0.01"), "{srm_exp}");
        assert!(srm_exp.contains("Measured, but not a verdict:"), "{srm_exp}");
        assert!(srm_exp.contains("tokens per merged family"), "{srm_exp}");
    }

    #[test]
    fn explanation_states_not_promising_direction() {
        let t = observations(200_000.0, 30);
        let c = observations(100_000.0, 30);
        let verdict = summarize(
            &t,
            &c,
            HeadlineMetric::TokensPerMergedFamily,
            &VerdictContext::default(),
        );
        assert_eq!(verdict.state, ExperimentVerdictState::NotPromising);
        let exp = verdict.explanation.expect("not promising explanation");
        assert!(exp.contains("100k more tokens per merged family"), "{exp}");
        assert!(exp.contains("more)"), "{exp}");
        assert!(!exp.contains("for per ") && !exp.contains("interpreting per "), "{exp}");
    }

    fn constant_observations(value: f64, n: usize) -> Sample {
        Sample {
            families: vec![(value, 1.0); n],
            comparison_families: n as u64,
            ..Default::default()
        }
    }

    fn priced(mut sample: Sample, usd: f64) -> Sample {
        let n = sample.families.len();
        sample.priced_usd = vec![(usd, 1.0); n];
        sample.priced_runs = n as u64;
        sample.merged_families = n as u64;
        sample
    }

    #[test]
    fn explanation_states_usd_direction_independently_of_token_direction() {
        let fewer_tokens_more_usd = summarize(
            &priced(constant_observations(50_000.0, 30), 0.90),
            &priced(constant_observations(100_000.0, 30), 0.10),
            HeadlineMetric::StagePerRun("post_merge_review"),
            &VerdictContext::default(),
        );
        let fewer = fewer_tokens_more_usd.explanation.expect("fewer more-usd");
        assert!(fewer.contains("50k fewer tokens per post merge review run"), "{fewer}");
        assert!(fewer.contains("≈$0.80/run more"), "{fewer}");

        let more_tokens_less_usd = summarize(
            &priced(constant_observations(100_000.0, 30), 0.10),
            &priced(constant_observations(50_000.0, 30), 0.90),
            HeadlineMetric::StagePerRun("post_merge_review"),
            &VerdictContext::default(),
        );
        let more = more_tokens_less_usd.explanation.expect("more less-usd");
        assert!(more.contains("50k more tokens per post merge review run"), "{more}");
        assert!(more.contains("≈$0.80/run less"), "{more}");

        let same_tokens = summarize(
            &priced(constant_observations(50_000.0, 30), 0.40),
            &priced(constant_observations(50_000.0, 30), 0.40),
            HeadlineMetric::StagePerRun("post_merge_review"),
            &VerdictContext::default(),
        );
        let same = same_tokens.explanation.expect("same tokens");
        assert!(
            same.contains("averaged the same tokens per post merge review run"),
            "{same}"
        );
        assert!(same.contains("≈$0.00/run"), "{same}");
        assert!(!same.contains("≈$0.00/run more"), "{same}");
        assert!(!same.contains("≈$0.00/run less"), "{same}");

        let sub_cent = summarize(
            &priced(constant_observations(50_000.0, 30), 0.004),
            &priced(constant_observations(50_000.0, 30), 0.001),
            HeadlineMetric::StagePerRun("post_merge_review"),
            &VerdictContext::default(),
        );
        let tiny = sub_cent.explanation.expect("sub-cent");
        assert!(tiny.contains("≈<$0.01/run more"), "{tiny}");
    }

    #[test]
    fn explanation_keeps_effect_usd_interval_and_guardrail_on_every_branch() {
        let shortfall = VerdictContext {
            guardrail: Some(GuardrailCheck {
                unit: "qualifying events".into(),
                required_per_arm: 40,
                treatment_observed: 30,
                control_observed: 28,
                observed_unknown: false,
            }),
            ..Default::default()
        };

        let mut t_incomplete = priced(observations(10_000.0, 30), 0.30);
        t_incomplete.unmeasured_runs = 2;
        t_incomplete.unmeasured_families = 2;
        let incomplete = summarize(
            &t_incomplete,
            &priced(observations(100_000.0, 30), 0.90),
            HeadlineMetric::StagePerFinishedFamily("filed_work"),
            &shortfall,
        );
        assert_eq!(incomplete.state, ExperimentVerdictState::CannotTell);
        let incomplete_exp = incomplete.explanation.expect("incomplete");
        assert!(
            incomplete_exp.contains(
                "Token data is missing or partial for 2 of 32 treatment and 0 of 30 control families; more than 5% of an arm stops a verdict."
            ),
            "{incomplete_exp}"
        );
        assert!(
            incomplete_exp.contains("fewer tokens per filed work finished family"),
            "{incomplete_exp}"
        );
        assert!(incomplete_exp.contains("≈$0.60/family less"), "{incomplete_exp}");
        assert!(incomplete_exp.contains("95% interval"), "{incomplete_exp}");
        assert!(
            incomplete_exp.contains("guardrail sample 28/40 not reached"),
            "{incomplete_exp}"
        );

        let mut t_mismatch = priced(observations(10_000.0, 30), 0.30);
        t_mismatch.writes.in_input = 30;
        let mut c_mismatch = priced(observations(100_000.0, 30), 0.90);
        c_mismatch.writes.unrecorded = 30;
        let class_only = summarize(
            &t_mismatch,
            &c_mismatch,
            HeadlineMetric::TokensPerMergedFamily,
            &shortfall,
        );
        let class_exp = class_only.explanation.expect("class mismatch");
        assert!(class_exp.contains("cannot be taken out of both"), "{class_exp}");
        // The arms' prices cover different writes, so no cost delta is shown.
        assert!(!class_exp.contains("≈$"), "{class_exp}");
        assert!(class_exp.contains("guardrail sample 28/40 not reached"), "{class_exp}");

        let srm_ctx = VerdictContext {
            ratio_warning: true,
            sample_ratio: Some(SampleRatioCheck {
                treatment_families: 40,
                control_families: 16,
                two_sided_p_value: Some(0.0095),
                warning_p_value: 0.01,
            }),
            guardrail: shortfall.guardrail.clone(),
            ..Default::default()
        };
        let srm = summarize(
            &priced(observations(10_000.0, 30), 0.30),
            &priced(observations(100_000.0, 30), 0.90),
            HeadlineMetric::TokensPerMergedFamily,
            &srm_ctx,
        );
        let srm_exp = srm.explanation.expect("srm+guardrail");
        assert!(srm_exp.contains("p=0.009"), "{srm_exp}");
        assert!(srm_exp.contains(" < 0.01"), "{srm_exp}");
        assert!(!srm_exp.contains("p=0.010"), "{srm_exp}");
        assert!(srm_exp.contains("Measured, but not a verdict:"), "{srm_exp}");
        assert!(srm_exp.contains("≈$0.60/family less"), "{srm_exp}");
        assert!(srm_exp.contains("95% interval"), "{srm_exp}");
        assert!(srm_exp.contains("guardrail sample 28/40 not reached"), "{srm_exp}");

        let tiny_p = VerdictContext {
            ratio_warning: true,
            sample_ratio: Some(SampleRatioCheck {
                treatment_families: 40,
                control_families: 16,
                two_sided_p_value: Some(4e-4),
                warning_p_value: 0.01,
            }),
            ..Default::default()
        };
        let tiny = summarize(
            &observations(10.0, 30),
            &observations(100.0, 30),
            HeadlineMetric::TokensPerMergedFamily,
            &tiny_p,
        )
        .explanation
        .expect("tiny p");
        assert!(tiny.contains("p=4.00e-4 < 0.01"), "{tiny}");
        assert!(!tiny.contains("p=0.000"), "{tiny}");

        let zero_var = summarize(
            &priced(constant_observations(100_000.0, 30), 0.90),
            &priced(constant_observations(50_000.0, 30), 0.30),
            HeadlineMetric::TokensPerMergedFamily,
            &shortfall,
        );
        assert_eq!(zero_var.state, ExperimentVerdictState::CannotTell);
        let zero_exp = zero_var.explanation.expect("zero variance");
        assert!(
            zero_exp.contains("The measured samples show no variation"),
            "{zero_exp}"
        );
        assert!(zero_exp.contains("50k more tokens per merged family"), "{zero_exp}");
        assert!(zero_exp.contains("≈$0.60/family more"), "{zero_exp}");
        assert!(zero_exp.contains("guardrail sample 28/40 not reached"), "{zero_exp}");

        let early_ctx = VerdictContext {
            guardrail: Some(GuardrailCheck {
                unit: "qualifying events".into(),
                required_per_arm: 40,
                treatment_observed: 8,
                control_observed: 6,
                observed_unknown: false,
            }),
            ..Default::default()
        };
        let early = summarize(
            &observations(10_000.0, 8),
            &observations(20_000.0, 6),
            HeadlineMetric::StagePerFinishedFamily("filed_work"),
            &early_ctx,
        );
        assert_eq!(
            early.explanation.as_deref(),
            Some(
                "Need at least 15 comparison and 15 measured families per arm for tokens per filed work finished family (currently 8/15 treatment, 6/15 control); guardrail sample 6/40 not reached."
            )
        );
        assert!(early.delta.is_none());
        assert!(early.interval_low.is_none());

        let unknown_ctx = VerdictContext {
            guardrail: Some(GuardrailCheck {
                unit: "qualifying events".into(),
                required_per_arm: 40,
                treatment_observed: 0,
                control_observed: 0,
                observed_unknown: true,
            }),
            ..Default::default()
        };
        let unknown = summarize(
            &observations(10_000.0, 30),
            &observations(100_000.0, 30),
            HeadlineMetric::TokensPerMergedFamily,
            &unknown_ctx,
        )
        .explanation
        .expect("unknown guardrail");
        assert!(
            unknown.contains("guardrail sample unknown/40 qualifying events not reached"),
            "{unknown}"
        );

        let review = summarize(
            &observations(10_000.0, 30),
            &observations(100_000.0, 30),
            HeadlineMetric::TokensPerMergedFamily,
            &VerdictContext {
                review_batches: Some(ReviewBatchesCheck {
                    treatment_per_pr: 2.0,
                    control_per_pr: 1.0,
                }),
                ..Default::default()
            },
        )
        .explanation
        .expect("review cycles");
        assert!(
            review.contains("review batches/PR +1.00 (treatment 2.00 vs control 1.00)"),
            "{review}"
        );
    }

    #[test]
    fn format_p_value_does_not_round_to_the_threshold_or_zero() {
        let near_threshold = format_p_value(0.0095, 0.01);
        assert_ne!(near_threshold, "0.010");
        assert_ne!(near_threshold, "0");
        let parsed: f64 = near_threshold.parse().unwrap();
        assert!(parsed > 0.0 && parsed < 0.01, "{near_threshold}");
        assert_eq!(format_p_value(0.002, 0.01), "0.002");
        assert_eq!(format_p_value(4e-4, 0.01), "4.00e-4");
        assert_eq!(format_p_value(1e-8, 0.01), "1.00e-8");
        assert_eq!(format_threshold(0.01), "0.01");
    }

    fn pipeline_run(
        id: impl Into<String>,
        stage: &str,
        tokens: i64,
        model: &str,
    ) -> boss_engine_storage_values::CostRunRecord {
        let mut run = claude_run(id, stage, tokens);
        run.driver = Some("claude".into());
        run.model = Some(model.to_owned());
        run
    }

    fn pipeline_family(
        arm: &str,
        i: usize,
        stage: &str,
        tokens: i64,
        model: &str,
        review_batches: u64,
    ) -> FamilyOutcomeRecord {
        let mut family = enrolled_family(
            arm,
            format!("{arm}-{i}"),
            "claude",
            vec![pipeline_run(format!("{arm}-{i}"), stage, tokens, model)],
        );
        family.review_batches = review_batches;
        family
    }

    fn pipeline_families(
        t_n: usize,
        c_n: usize,
        t_tokens: i64,
        c_tokens: i64,
        t_model: &str,
        c_model: &str,
        stage: &str,
    ) -> Vec<FamilyOutcomeRecord> {
        let mut families = Vec::new();
        for i in 0..t_n {
            families.push(pipeline_family(TREATMENT, i, stage, t_tokens, t_model, 0));
        }
        for i in 0..c_n {
            families.push(pipeline_family(CONTROL, i, stage, c_tokens, c_model, 0));
        }
        families
    }

    #[test]
    fn pipeline_explanation_includes_priced_usd_and_withholds_above_unpriced_share() {
        let priced = pipeline_families(
            16,
            16,
            500_000,
            1_000_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        let priced_report = super::super::build_experiment_outcomes_with_options(
            &priced,
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        let priced_exp = priced_report
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
            .explanation
            .expect("priced explanation");
        assert!(
            priced_exp.contains("fewer tokens per filed work finished family"),
            "{priced_exp}"
        );
        assert!(priced_exp.contains("≈$1.00/family less"), "{priced_exp}");
        assert!(priced_exp.contains("95% interval"), "{priced_exp}");
        assert!(priced_exp.contains("guardrail"), "{priced_exp}");

        let mut withheld = pipeline_families(
            30,
            30,
            500_000,
            1_000_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        withheld[0].runs[0].model = Some("not-a-priced-model".into());
        withheld[1].runs[0].model = Some("not-a-priced-model".into());
        let withheld_report = super::super::build_experiment_outcomes_with_options(
            &withheld,
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        let withheld_exp = withheld_report
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
            .explanation
            .expect("withheld explanation");
        assert!(
            withheld_exp.contains("fewer tokens per filed work finished family"),
            "{withheld_exp}"
        );
        assert!(!withheld_exp.contains("≈$"), "{withheld_exp}");
        assert!(withheld_exp.contains("95% interval"), "{withheld_exp}");
    }

    #[test]
    fn pipeline_explanation_includes_guardrail_and_sample_ratio() {
        let families = pipeline_families(
            16,
            16,
            10_000,
            100_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        let report = super::super::build_experiment_outcomes_with_options(
            &families,
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                expected_treatment_share: Some(0.9),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        let health = report.health.unwrap();
        assert!(health.overall.sample_ratio.warning);
        let exp = health.overall.verdict.unwrap().explanation.expect("srm pipeline");
        assert!(exp.contains("Arm sizes do not match"), "{exp}");
        assert!(exp.contains("16 treatment vs 16 control families"), "{exp}");
        assert!(exp.contains("p="), "{exp}");
        assert!(exp.contains(" < 0.01"), "{exp}");
        assert!(exp.contains("Measured, but not a verdict:"), "{exp}");
        assert!(exp.contains("≈$"), "{exp}");
        assert!(exp.contains("guardrail"), "{exp}");
    }

    #[test]
    fn pipeline_explanation_covers_incomplete_zero_variance_unknown_guardrail_and_review_cycles() {
        let mut incomplete = pipeline_families(
            16,
            16,
            10_000,
            100_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        incomplete[0].runs[0].output_tokens = None;
        let incomplete_report = super::super::build_experiment_outcomes_with_options(
            &incomplete,
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        let incomplete_exp = incomplete_report
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
            .explanation
            .expect("incomplete pipeline");
        assert!(
            incomplete_exp.contains("Token data is missing or partial for 1 of 16 treatment"),
            "{incomplete_exp}"
        );
        assert!(incomplete_exp.contains("guardrail"), "{incomplete_exp}");
        assert!(incomplete_exp.contains("95% interval"), "{incomplete_exp}");

        let zero = pipeline_families(
            16,
            16,
            100_000,
            50_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        let zero_report = super::super::build_experiment_outcomes_with_options(
            &zero,
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        let zero_exp = zero_report
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
            .explanation
            .expect("zero variance pipeline");
        assert!(zero_exp.contains("show no variation"), "{zero_exp}");
        assert!(
            zero_exp.contains("50k more tokens per filed work finished family"),
            "{zero_exp}"
        );
        assert!(zero_exp.contains("≈$"), "{zero_exp}");
        assert!(zero_exp.contains("guardrail"), "{zero_exp}");

        let unknown_families = pipeline_families(
            16,
            16,
            10_000,
            100_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        let unknown_report = super::super::build_experiment_outcomes_with_options(
            &unknown_families,
            &ExperimentOutcomesOptions {
                experiment: Some("investigation_routing"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                reached_stage: true,
                ..Default::default()
            },
        );
        let unknown_exp = unknown_report
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
            .explanation
            .expect("unknown guardrail pipeline");
        assert!(unknown_exp.contains("unknown/"), "{unknown_exp}");
        assert!(unknown_exp.contains("not reached"), "{unknown_exp}");

        let mut review = pipeline_families(
            16,
            16,
            10_000,
            100_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        for family in &mut review {
            family.review_batches = if family.family_root.starts_with(TREATMENT) {
                2
            } else {
                1
            };
        }
        let review_report = super::super::build_experiment_outcomes_with_options(
            &review,
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        let review_exp = review_report
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
            .explanation
            .expect("review cycles pipeline");
        assert!(
            review_exp.contains("review batches/PR +1.00 (treatment 2.00 vs control 1.00)"),
            "{review_exp}"
        );
    }

    #[test]
    fn explanation_review_batches_matches_cohort_outcome_row_when_unmerged_families_differ() {
        // Merged families alone have treatment 1.00 vs control 1.50 (-0.50),
        // while unmerged treatment families carry extra review batches so the
        // displayed cohort outcome row is treatment 2.00 vs control 1.50 (+0.50).
        let mut families = pipeline_families(
            16,
            16,
            10_000,
            100_000,
            "claude-sonnet-5-5",
            "claude-sonnet-5-5",
            "filed_work",
        );
        for family in &mut families {
            family.review_batches = if family.family_root.starts_with(TREATMENT) {
                1
            } else {
                // 16 control families with alternating 1 and 2 => mean 1.50.
                let idx: usize = family.family_root.rsplit('-').next().unwrap().parse().unwrap();
                if idx.is_multiple_of(2) { 1 } else { 2 }
            };
        }
        // Add 4 unmerged treatment families with 6 review batches each:
        // treatment cohort = (16 * 1 + 4 * 6) / 20 = 40 / 20 = 2.00 (delta +0.50 vs control 1.50).
        for i in 16..20 {
            let mut unmerged = pipeline_family(TREATMENT, i, "filed_work", 10_000, "claude-sonnet-5-5", 6);
            unmerged.merged = false;
            families.push(unmerged);
        }
        let report = super::super::build_experiment_outcomes_with_options(
            &families,
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("filed_work"),
                applicable_drivers: Some(&["claude"]),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        let t_row = report.arms[0].outcomes.review_batches_per_pr.unwrap();
        let c_row = report.arms[1].outcomes.review_batches_per_pr.unwrap();
        assert!((t_row - 2.0).abs() < 1e-9, "t_row={t_row}");
        assert!((c_row - 1.5).abs() < 1e-9, "c_row={c_row}");
        let exp = report
            .health
            .unwrap()
            .overall
            .verdict
            .unwrap()
            .explanation
            .expect("explanation");
        assert!(
            exp.contains("review batches/PR +0.50 (treatment 2.00 vs control 1.50)"),
            "explanation must match the cohort outcome row rather than merged-only sample: {exp}"
        );
        assert!(!exp.contains("no increase in review cycles"), "{exp}");
    }
}
