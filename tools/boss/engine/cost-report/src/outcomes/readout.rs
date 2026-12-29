//! Per-metric treatment-minus-control 95% intervals and verdicts.
//!
//! Proportions use Newcombe's interval (built from each arm's Wilson
//! interval). Everything else is a percentile bootstrap, of the median for
//! skewed quantities (tokens, cost, time to merge) and of the mean for counts
//! per family.

use boss_engine_storage_values::{CostRunRecord, Enrolment, FamilyOutcomeRecord};
use boss_feature_flags::{ExperimentSwitchTime, QualificationSource};
use boss_protocol::{
    ExperimentListEntry, ExperimentMetricEstimate, ExperimentMetricUnit, ExperimentMetricVerdict, ExperimentOutcomes,
    ExperimentReadout, ExperimentReadoutPopulation, ExperimentTiming, FamilyOutcomeMetrics,
};

use super::measurement::{ClassCoverage, measure_family_runs, run_is_settled};
use super::verdict_guards::{
    self, ArmUnits, CacheWriteComparison, CacheWriteReporting, Guard, GuardInputs, Interval, compare_cache_writes,
};
use super::{
    CONTROL, ExperimentOutcomesOptions, MIN_COMPARABLE_FAMILIES_PER_ARM, StageScope, TREATMENT, cost, enrolment,
    resolve_qualification_source,
};

const CONFIDENCE_Z: f64 = 1.959_963_984_540_054;
const BOOTSTRAP_RESAMPLES: usize = 2_000;
/// Fixed, so the same families always produce the same interval.
const BOOTSTRAP_SEED: u64 = 0x626f_7373_6569_7631;

/// Fill `outcomes.readout` (and `whole_family_readout` when the experiment
/// declares a qualifying condition) from the families `outcomes` was built
/// from. Does nothing for a read with no experiment.
pub fn attach_readout(
    outcomes: &mut ExperimentOutcomes,
    families: &[FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
) {
    let Some(experiment) = options.experiment else {
        return;
    };
    let scope = options.primary_stage.map(|primary_stage| StageScope {
        experiment,
        primary_stage,
        predicate_label: options.run_predicate_label,
    });
    let source = resolve_qualification_source(options);
    let condition = scope.filter(|_| source != QualificationSource::PrimaryStage || options.reached_stage);
    let sample_ratio_warning = outcomes
        .health
        .as_ref()
        .is_some_and(|health| health.overall.sample_ratio.warning);

    let mut arms: [Vec<&FamilyOutcomeRecord>; 2] = [Vec::new(), Vec::new()];
    for family in families.iter().filter(|family| family.exclusion.is_none()) {
        match enrolment(family, options.applicable_drivers, options.enrol_kiro) {
            Enrolment::Arm(TREATMENT) => arms[0].push(family),
            Enrolment::Arm(CONTROL) => arms[1].push(family),
            _ => {}
        }
    }
    let [treatment, control] = arms;

    let Some(scope) = condition else {
        outcomes.readout = Some(build(
            ExperimentReadoutPopulation::AllFamilies,
            &treatment,
            &control,
            0,
            sample_ratio_warning,
            options,
        ));
        outcomes.whole_family_readout = None;
        return;
    };
    let mut unknown = 0;
    let mut qualifying = |cohort: &[&'_ FamilyOutcomeRecord]| -> Vec<usize> {
        let mut kept = Vec::new();
        for (index, family) in cohort.iter().enumerate() {
            let answers: Vec<Option<bool>> = scope
                .matching_runs(family)
                .into_iter()
                .map(|run| run_qualifies(source, experiment, family, run))
                .collect();
            if answers.contains(&Some(true)) {
                kept.push(index);
            } else if answers.contains(&None) {
                unknown += 1;
            }
        }
        kept
    };
    let treatment_qualifying: Vec<_> = qualifying(&treatment).into_iter().map(|i| treatment[i]).collect();
    let control_qualifying: Vec<_> = qualifying(&control).into_iter().map(|i| control[i]).collect();
    outcomes.readout = Some(build(
        ExperimentReadoutPopulation::QualifyingFamilies,
        &treatment_qualifying,
        &control_qualifying,
        unknown,
        sample_ratio_warning,
        options,
    ));
    outcomes.whole_family_readout = Some(build(
        ExperimentReadoutPopulation::AllFamilies,
        &treatment,
        &control,
        0,
        sample_ratio_warning,
        options,
    ));
}

/// Launch and switch times for the report. The window starts at `since`, or at
/// the first launch when unbounded; only an exactly recorded switch inside it
/// raises the state-change warning.
pub fn experiment_timing(
    first_launch_epoch_s: Option<i64>,
    switch: ExperimentSwitchTime,
    since_epoch_s: Option<i64>,
    until_epoch_s: Option<i64>,
) -> ExperimentTiming {
    let start = since_epoch_s.or(first_launch_epoch_s);
    let changed = switch
        .switched_on
        .zip(start)
        .is_some_and(|(at, start)| at > start && until_epoch_s.is_none_or(|until| at < until));
    ExperimentTiming::builder()
        .maybe_first_launch_epoch_s(first_launch_epoch_s)
        .running(switch.running)
        .maybe_switched_on_epoch_s(switch.switched_on)
        .maybe_switched_on_by_epoch_s(switch.switched_on_by)
        .state_changed_in_window(changed)
        .build()
}

/// Whether `run` met the qualifying condition of `experiment`; `None` when the
/// launch recorded no answer.
pub(super) fn run_qualifies(
    source: QualificationSource,
    experiment: &str,
    family: &FamilyOutcomeRecord,
    run: &CostRunRecord,
) -> Option<bool> {
    match source {
        QualificationSource::InvestigationRouting => {
            family.run_investigation_routing_qualification.get(&run.run_id).copied()
        }
        QualificationSource::ExperimentMatches => family
            .run_experiment_matches
            .get(&run.run_id)
            .map(|keys| keys.iter().any(|key| key == experiment)),
        QualificationSource::PrimaryStage => Some(true),
    }
}

/// The merged families whose tokens and cost are final. A run can read as
/// completed while its execution is still capturing tokens, so, as for the
/// headline verdict, a family counts only once every contributing execution
/// has settled, unless the legacy live verdict is on.
fn measurable<'a>(cohort: &[&'a FamilyOutcomeRecord], legacy_live_verdict: bool) -> Vec<&'a FamilyOutcomeRecord> {
    cohort
        .iter()
        .copied()
        .filter(|family| family.merged && (legacy_live_verdict || family.runs.iter().all(run_is_settled)))
        .collect()
}

/// One arm's observations for every metric.
#[derive(bon::Builder)]
struct ArmSamples {
    families: u64,
    merged: u64,
    ci_observed: u64,
    ci_passes: u64,
    tokens: Vec<f64>,
    tokens_unmeasured: u64,
    /// Families left out of `tokens` because one of their runs is partly
    /// measured. Zero under the legacy rules, which count such a family.
    tokens_partial: u64,
    token_classes: ClassCoverage,
    /// Cache-write reporting of the runs counted in `tokens`.
    token_writes: CacheWriteReporting,
    usd: Vec<f64>,
    revisions: Vec<f64>,
    findings: Vec<f64>,
    followups: Vec<f64>,
    merge_secs: Vec<f64>,
    slot_secs: Vec<f64>,
    ci_fixes: Vec<f64>,
    closed_unmerged: u64,
}

impl ArmSamples {
    fn new(
        cohort: &[&FamilyOutcomeRecord],
        measurable: &[&FamilyOutcomeRecord],
        legacy_rules: bool,
        without_cache_writes: bool,
    ) -> Self {
        let merged: Vec<&FamilyOutcomeRecord> = cohort.iter().copied().filter(|family| family.merged).collect();
        let mut tokens = Vec::with_capacity(measurable.len());
        let mut tokens_unmeasured = 0u64;
        let mut tokens_partial = 0u64;
        let mut token_classes = ClassCoverage::default();
        let mut token_writes = CacheWriteReporting::default();
        for family in measurable {
            // Credit-billed and mixed families stay in enrolment and in the
            // non-token metrics; they are not token observations and must not
            // mark coverage incomplete.
            if super::cost::family_has_credit_billed_run(family) {
                continue;
            }
            let partial_before = token_classes.blocking_partial_runs();
            match measure_family_runs(&family.runs, &mut token_classes).0 {
                None => tokens_unmeasured += 1,
                Some(_) if !legacy_rules && token_classes.blocking_partial_runs() > partial_before => {
                    tokens_partial += 1
                }
                Some(total) => {
                    let removed: i64 = family
                        .runs
                        .iter()
                        .filter(|run| !crate::is_never_launched(run))
                        .map(|run| token_writes.count(run, without_cache_writes))
                        .sum();
                    tokens.push((total - removed) as f64);
                }
            }
        }
        Self {
            slot_secs: super::slot_time::samples(measurable),
            ci_fixes: cohort.iter().map(|family| family.ci_fix_loops as f64).collect(),
            closed_unmerged: cohort
                .iter()
                .filter(|family| family.pr_outcome.as_deref() == Some("closed_unmerged"))
                .count() as u64,
            families: cohort.len() as u64,
            merged: merged.len() as u64,
            ci_observed: cohort.iter().filter(|family| family.first_ci.is_some()).count() as u64,
            ci_passes: cohort.iter().filter(|family| family.first_ci == Some(true)).count() as u64,
            tokens_unmeasured,
            tokens_partial,
            token_classes,
            token_writes,
            tokens,
            usd: cost::fold_arm_cost(measurable, measurable).family_usd,
            revisions: cohort.iter().map(|family| family.revisions as f64).collect(),
            findings: cohort.iter().map(|family| family.findings as f64).collect(),
            followups: merged.iter().map(|family| family.followups as f64).collect(),
            merge_secs: merged
                .iter()
                .filter_map(|family| {
                    let secs = family.merged_at_epoch_s?.checked_sub(family.opened_at_epoch_s?)?;
                    (secs >= 0).then_some(secs as f64)
                })
                .collect(),
        }
    }
}

#[derive(Clone, Copy)]
enum Better {
    Higher,
    Lower,
}

#[derive(Clone, Copy)]
enum Statistic {
    Median,
    Mean,
}

/// What a metric is, apart from its observations.
#[derive(Clone, Copy)]
struct Metric {
    id: &'static str,
    estimand: &'static str,
    unit: ExperimentMetricUnit,
    better: Better,
}

fn build(
    population: ExperimentReadoutPopulation,
    treatment: &[&FamilyOutcomeRecord],
    control: &[&FamilyOutcomeRecord],
    unknown_qualification_families: u64,
    sample_ratio_warning: bool,
    options: &ExperimentOutcomesOptions<'_>,
) -> ExperimentReadout {
    let legacy_rules = options.legacy_verdict_rules;
    let treatment_measurable = measurable(treatment, options.legacy_live_verdict);
    let control_measurable = measurable(control, options.legacy_live_verdict);
    let arms = |without_cache_writes| {
        (
            ArmSamples::new(treatment, &treatment_measurable, legacy_rules, without_cache_writes),
            ArmSamples::new(control, &control_measurable, legacy_rules, without_cache_writes),
        )
    };
    let (mut t, mut c) = arms(false);
    if !legacy_rules
        && compare_cache_writes(&t.token_writes, &c.token_writes) == CacheWriteComparison::WithoutCacheWrites
    {
        (t, c) = arms(true);
    }
    // What a guard leaves a metric reading when it holds a verdict back.
    let held = if legacy_rules {
        ExperimentMetricVerdict::NoClearDifference
    } else {
        ExperimentMetricVerdict::CannotTell
    };
    let treatment_metrics: FamilyOutcomeMetrics = super::metrics(&treatment_measurable);
    let control_metrics = super::metrics(&control_measurable);
    let cost_withheld = cost::cost_delta_shortfall(&treatment_metrics, &control_metrics);

    use ExperimentMetricUnit::{Count, Proportion, Seconds, Tokens, Usd};
    let metric = |id, estimand, unit, better| Metric {
        id,
        estimand,
        unit,
        better,
    };
    let tokens = sampled(
        metric(
            "tokens_per_merged_family",
            "median tokens per merged family",
            Tokens,
            Better::Lower,
        ),
        Statistic::Median,
        &t.tokens,
        &c.tokens,
    );
    let tokens = if legacy_rules {
        hold_back(tokens, token_coverage_hold_reason(&t, &c), held)
    } else {
        guard_tokens(tokens, &t, &c)
    };
    let metrics = [
        withhold(
            sampled(
                metric(
                    "mean_cost_per_merged_family",
                    "mean estimated USD per merged family (all revisions and CI fixes)",
                    Usd,
                    Better::Lower,
                ),
                Statistic::Mean,
                &t.usd,
                &c.usd,
            ),
            cost_withheld.clone(),
        ),
        hold_back(
            sampled(
                metric(
                    "worker_slot_seconds_per_merged_family",
                    "mean recorded worker-slot seconds per merged family",
                    Seconds,
                    Better::Lower,
                ),
                Statistic::Mean,
                &t.slot_secs,
                &c.slot_secs,
            ),
            (t.slot_secs.len() != treatment_measurable.len() || c.slot_secs.len() != control_measurable.len())
                .then(|| "Incomplete recorded worker-slot time coverage".to_owned()),
            held,
        ),
        sampled(
            metric(
                "ci_fix_runs_per_family",
                "mean CI-fix runs per PR family",
                Count,
                Better::Lower,
            ),
            Statistic::Mean,
            &t.ci_fixes,
            &c.ci_fixes,
        ),
        proportion(
            metric(
                "closed_unmerged_rate",
                "share of PR families closed unmerged",
                Proportion,
                Better::Lower,
            ),
            (t.closed_unmerged, t.families),
            (c.closed_unmerged, c.families),
        ),
        proportion(
            metric("merge_rate", "share of PR families merged", Proportion, Better::Higher),
            (t.merged, t.families),
            (c.merged, c.families),
        ),
        proportion(
            metric(
                "first_ci_pass_rate",
                "share of PR families passing CI on the first attempt",
                Proportion,
                Better::Higher,
            ),
            (t.ci_passes, t.ci_observed),
            (c.ci_passes, c.ci_observed),
        ),
        tokens,
        withhold(
            sampled(
                metric(
                    "cost_per_merged_family",
                    "median estimated USD per merged family",
                    Usd,
                    Better::Lower,
                ),
                Statistic::Median,
                &t.usd,
                &c.usd,
            ),
            cost_withheld,
        ),
        sampled(
            metric(
                "revisions_per_family",
                "mean revisions per PR family",
                Count,
                Better::Lower,
            ),
            Statistic::Mean,
            &t.revisions,
            &c.revisions,
        ),
        sampled(
            metric(
                "findings_per_pr",
                "mean review findings per PR family",
                Count,
                Better::Lower,
            ),
            Statistic::Mean,
            &t.findings,
            &c.findings,
        ),
        sampled(
            metric(
                "followups_per_merged_pr",
                "mean post-merge follow-ups per merged family",
                Count,
                Better::Lower,
            ),
            Statistic::Mean,
            &t.followups,
            &c.followups,
        ),
        sampled(
            metric(
                "time_to_merge",
                "median time to merge per merged family",
                Seconds,
                Better::Lower,
            ),
            Statistic::Median,
            &t.merge_secs,
            &c.merge_secs,
        ),
    ];
    let imbalance = sample_ratio_warning.then(|| "the arms' sizes do not match the expected split".to_owned());
    ExperimentReadout::builder()
        .population(population)
        .treatment_families(t.families)
        .control_families(c.families)
        .min_per_arm(MIN_COMPARABLE_FAMILIES_PER_ARM)
        .unknown_qualification_families(unknown_qualification_families)
        .metrics(
            metrics
                .into_iter()
                .map(|estimate| hold_back(estimate, imbalance.clone(), held))
                .collect(),
        )
        .build()
}

/// The tokens row under the headline's rules for missing data and cache
/// writes: what stops a verdict reads "cannot tell", and otherwise the row says
/// what was left out or compared differently.
fn guard_tokens(mut estimate: ExperimentMetricEstimate, t: &ArmSamples, c: &ArmSamples) -> ExperimentMetricEstimate {
    if estimate.verdict == ExperimentMetricVerdict::NotEnoughData {
        return estimate;
    }
    let units = |arm: &ArmSamples| ArmUnits {
        measured: arm.tokens.len() as u64,
        left_out: arm.tokens_unmeasured + arm.tokens_partial,
    };
    let inputs = GuardInputs {
        // An arm-size mismatch holds back every metric, not just this one.
        ratio_warning: false,
        treatment: units(t),
        control: units(c),
        cache_writes: compare_cache_writes(&t.token_writes, &c.token_writes),
        treatment_unrecorded_share: t.token_writes.unrecorded_share(),
        control_unrecorded_share: c.token_writes.unrecorded_share(),
        interval: estimate
            .difference
            .zip(estimate.interval_low)
            .zip(estimate.interval_high)
            .zip(estimate.control)
            .map(|(((delta, low), high), control)| Interval {
                delta,
                low,
                high,
                control,
            }),
    };
    let stops: Vec<String> = verdict_guards::tripped(&inputs)
        .into_iter()
        // Identical samples in both arms are a real "no difference" here.
        .filter(|guard| *guard != Guard::NoVariation)
        .map(|guard| verdict_guards::sentence(guard, &inputs, "", "families"))
        .collect();
    if stops.is_empty() {
        let caveats = verdict_guards::caveats(&inputs, &t.token_writes, &c.token_writes, "families");
        estimate.reason = (!caveats.is_empty()).then(|| caveats.join(" "));
        return estimate;
    }
    hold_back(estimate, Some(stops.join(" ")), ExperimentMetricVerdict::CannotTell)
}

fn token_coverage_hold_reason(t: &ArmSamples, c: &ArmSamples) -> Option<String> {
    let mut reasons = Vec::new();
    let unmeasured = t.tokens_unmeasured + c.tokens_unmeasured;
    if unmeasured > 0 {
        reasons.push(format!("{unmeasured} merged families have unmeasured tokens"));
    }
    let partial = t.token_classes.blocking_partial_runs() + c.token_classes.blocking_partial_runs();
    if partial > 0 {
        let runs = if partial == 1 {
            "1 run has".to_owned()
        } else {
            format!("{partial} runs have")
        };
        reasons.push(format!("{runs} incomplete token-class coverage"));
    }
    if t.token_classes.classes_differ(&c.token_classes) {
        reasons.push("arms report different token classes".to_owned());
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

fn below_gate(treatment_n: u64, control_n: u64) -> Option<String> {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM;
    (treatment_n < min || control_n < min)
        .then(|| format!("needs {min} per arm; treatment has {treatment_n}, control {control_n}"))
}

/// Both arms' values, with a difference, interval and verdict only when both
/// clear the gate. `interval` is computed only then.
fn estimate(
    metric: Metric,
    (treatment, treatment_n): (Option<f64>, u64),
    (control, control_n): (Option<f64>, u64),
    interval: impl FnOnce() -> (f64, f64),
) -> ExperimentMetricEstimate {
    let shortfall = below_gate(treatment_n, control_n);
    let compared = treatment.zip(control).filter(|_| shortfall.is_none());
    let bounds = compared.map(|_| interval());
    let verdict = match bounds {
        None => ExperimentMetricVerdict::NotEnoughData,
        Some((low, high)) if low > 0.0 || high < 0.0 => match (metric.better, low > 0.0) {
            (Better::Higher, true) | (Better::Lower, false) => ExperimentMetricVerdict::TreatmentBetter,
            _ => ExperimentMetricVerdict::TreatmentWorse,
        },
        Some(_) => ExperimentMetricVerdict::NoClearDifference,
    };
    ExperimentMetricEstimate::builder()
        .metric(metric.id)
        .estimand(metric.estimand)
        .unit(metric.unit)
        .treatment_n(treatment_n)
        .control_n(control_n)
        .maybe_treatment(treatment)
        .maybe_control(control)
        .maybe_difference(compared.map(|(t, c)| t - c))
        .maybe_interval_low(bounds.map(|b| b.0))
        .maybe_interval_high(bounds.map(|b| b.1))
        .verdict(verdict)
        .maybe_reason(shortfall)
        .build()
}

/// Keep the interval but claim nothing clear from it: the row reads `held`.
fn hold_back(
    mut estimate: ExperimentMetricEstimate,
    reason: Option<String>,
    held: ExperimentMetricVerdict,
) -> ExperimentMetricEstimate {
    if let Some(reason) = reason
        && estimate.verdict != ExperimentMetricVerdict::NotEnoughData
    {
        estimate.verdict = held;
        estimate.reason = Some(match estimate.reason.take() {
            Some(earlier) => format!("{earlier}; {reason}"),
            None => reason,
        });
    }
    estimate
}

/// Keep each arm's own value but drop the comparison altogether.
fn withhold(mut estimate: ExperimentMetricEstimate, reason: Option<String>) -> ExperimentMetricEstimate {
    if reason.is_some() {
        estimate.difference = None;
        estimate.interval_low = None;
        estimate.interval_high = None;
        estimate.verdict = ExperimentMetricVerdict::NotEnoughData;
        estimate.reason = reason;
    }
    estimate
}

fn proportion(metric: Metric, treatment: (u64, u64), control: (u64, u64)) -> ExperimentMetricEstimate {
    let share = |(hits, n): (u64, u64)| (n > 0).then(|| hits as f64 / n as f64);
    estimate(
        metric,
        (share(treatment), treatment.1),
        (share(control), control.1),
        || newcombe(treatment, control),
    )
}

/// Wilson score interval for `hits` of `n`; `n` must be non-zero.
fn wilson(hits: u64, n: u64) -> (f64, f64) {
    let (n, p) = (n as f64, hits as f64 / n as f64);
    let z2 = CONFIDENCE_Z * CONFIDENCE_Z;
    let centre = p + z2 / (2.0 * n);
    let spread = CONFIDENCE_Z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    let scale = 1.0 + z2 / n;
    ((centre - spread) / scale, (centre + spread) / scale)
}

fn newcombe(treatment: (u64, u64), control: (u64, u64)) -> (f64, f64) {
    let (p1, p2) = (
        treatment.0 as f64 / treatment.1 as f64,
        control.0 as f64 / control.1 as f64,
    );
    let (l1, u1) = wilson(treatment.0, treatment.1);
    let (l2, u2) = wilson(control.0, control.1);
    let difference = p1 - p2;
    (
        difference - (p1 - l1).hypot(u2 - p2),
        difference + (u1 - p1).hypot(p2 - l2),
    )
}

fn sampled(metric: Metric, statistic: Statistic, treatment: &[f64], control: &[f64]) -> ExperimentMetricEstimate {
    let point = |values: &[f64]| (!values.is_empty()).then(|| apply(statistic, &mut values.to_vec()));
    estimate(
        metric,
        (point(treatment), treatment.len() as u64),
        (point(control), control.len() as u64),
        || bootstrap(statistic, treatment, control),
    )
}

/// `values` must be non-empty; a median reorders it.
fn apply(statistic: Statistic, values: &mut [f64]) -> f64 {
    let n = values.len();
    match statistic {
        Statistic::Mean => values.iter().sum::<f64>() / n as f64,
        Statistic::Median => {
            let (below, upper, _) = values.select_nth_unstable_by(n / 2, f64::total_cmp);
            let upper = *upper;
            if n % 2 == 1 {
                upper
            } else {
                (below.iter().copied().fold(f64::NEG_INFINITY, f64::max) + upper) / 2.0
            }
        }
    }
}

/// SplitMix64.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Percentile 95% interval of `statistic(treatment) - statistic(control)`.
/// Both slices must be non-empty.
fn bootstrap(statistic: Statistic, treatment: &[f64], control: &[f64]) -> (f64, f64) {
    let sorted = |values: &[f64]| {
        let mut values = values.to_vec();
        values.sort_by(f64::total_cmp);
        values
    };
    let (treatment, control) = (sorted(treatment), sorted(control));
    let mut state = BOOTSTRAP_SEED;
    let mut scratch = Vec::new();
    let mut resample = |values: &[f64], state: &mut u64| {
        scratch.clear();
        scratch.extend((0..values.len()).map(|_| values[(next(state) % values.len() as u64) as usize]));
        apply(statistic, &mut scratch)
    };
    let mut differences: Vec<f64> = (0..BOOTSTRAP_RESAMPLES)
        .map(|_| resample(&treatment, &mut state) - resample(&control, &mut state))
        .collect();
    differences.sort_by(f64::total_cmp);
    let last = (BOOTSTRAP_RESAMPLES - 1) as f64;
    (
        differences[(last * 0.025).floor() as usize],
        differences[(last * 0.975).ceil() as usize],
    )
}

/// Map a live [`boss_feature_flags::ExperimentListing`] into the wire
/// [`ExperimentListEntry`] shape shared by `boss cost experiment` and
/// `bossctl flags list|set|unset`.
pub fn experiment_list_entry(listing: boss_feature_flags::ExperimentListing) -> ExperimentListEntry {
    use boss_feature_flags::ExperimentListState as State;
    let (state, waiting_on, held_by) = match listing.state {
        State::Off => ("off", Vec::new(), None),
        State::WaitingOn(flags) => ("waiting", flags.into_iter().map(str::to_owned).collect(), None),
        State::Held { holder } => ("held", Vec::new(), Some(holder.to_owned())),
        State::Split => ("split", Vec::new(), None),
        State::All => ("all", Vec::new(), None),
    };
    let applicable_drivers = listing
        .spec
        .focus
        .applicable_drivers
        .drivers()
        .map(|drivers| drivers.iter().map(|driver| (*driver).to_owned()).collect())
        .unwrap_or_default();
    ExperimentListEntry::builder()
        .description(listing.spec.description)
        .key(listing.spec.key)
        .state(state)
        .maybe_lane(listing.spec.lane.map(|lane| lane.as_str().to_owned()))
        .splits(listing.spec.splits)
        .requires(listing.spec.requires.iter().map(|flag| (*flag).to_owned()).collect())
        .waiting_on(waiting_on)
        .maybe_held_by(held_by)
        .applicable_drivers(applicable_drivers)
        .primary_stage(listing.spec.focus.primary_stage)
        .maybe_run_predicate_label(listing.spec.focus.run_predicate.map(|pred| pred.label().to_owned()))
        .build()
}

/// A closed experiment as a listing entry with state `finished`. It is not part
/// of the live listing: it holds no lane and no flag switches it.
pub fn finished_experiment_entry(retired: &boss_feature_flags::RetiredExperiment) -> ExperimentListEntry {
    use boss_feature_flags::RetiredExperimentOutcome as Outcome;
    let mut description = match retired.outcome {
        Outcome::Adopted => "Finished: adopted, the treatment is now the default.",
        Outcome::Dropped => "Finished: dropped, the treatment was removed.",
        Outcome::Restarted => "Finished: restarted under a new key without a decision.",
    }
    .to_owned();
    if let Some(successor) = retired.successor {
        description.push_str(&format!(" Replaced by `{successor}`."));
    }
    let applicable_drivers = retired
        .applicable_drivers
        .drivers()
        .map(|drivers| drivers.iter().map(|driver| (*driver).to_owned()).collect())
        .unwrap_or_default();
    ExperimentListEntry::builder()
        .key(retired.key)
        .description(description)
        .state("finished")
        .splits(false)
        .applicable_drivers(applicable_drivers)
        .maybe_primary_stage(retired.reporting_focus.map(|focus| focus.primary_stage.to_owned()))
        .build()
}

#[cfg(test)]
mod tests;
