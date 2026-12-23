//! PR-family outcomes per experiment arm (`boss cost experiment`).
//!
//! The Sol comparison (`super::sol`) generalised to any experiment key. The
//! work database projects each PR family into a [`FamilyOutcomeRecord`]; this
//! module decides which arm each family is in, leaves out the families that
//! cannot be compared, and folds the rest into per-arm and per-driver figures.
//! Nothing here reads a database or a flag, so every rule below is unit tested
//! on plain records.
//!
//! ## Enrolment
//!
//! A family enrols in the arm its first launched execution that records the
//! experiment drew. That is also the only arm it can have: a family in which
//! another launched execution recorded the other arm, or recorded nothing for
//! the experiment, is *mixed*, and a family in which any execution recorded
//! `stopped` is *stopped*. A family in which no execution recorded the
//! experiment is *not enrolled* when every launch recorded a valid arm set
//! without the key, or *not recorded* when any launch had missing or
//! unreadable arm data (or no execution launched before merge). All four are
//! left out of the arms and counted, so a flag flipped while a family was in
//! flight can neither move work between the arms nor hide that it happened,
//! and every family in the window is accounted for.

use std::collections::{BTreeMap, BTreeSet};

mod balance;
mod cost;
mod escape;
mod health;
mod measurement;
mod quota_share;
mod readout;
mod review_rounds;
mod verdict;

use measurement::{FamilyTokenGap, MeasuredFamily, measure_family_or_gap};
pub use readout::{attach_readout, experiment_list_entry, experiment_timing};

use boss_protocol::{
    AffectedStageRunDeltas, ArmOutcomes, DriverComparison, DriverOutcomes, ExperimentOutcomeDeltas, ExperimentOutcomes,
    FamilyOutcomeMetrics, KiroAllowance, QuotaCalibrationReport, StageTokens, StageTokensDelta,
};
use boss_usage_report::{PIPELINE_STAGES, RunFold, median, pipeline_stage_of, trimmed_mean};

use super::{CostRunRecord, fold_record};
pub use boss_engine_storage_values::{FamilyOutcomeRecord, RecordedLaunchArm};

/// Arm label of the one arm of the all-families figure.
pub const ALL_FAMILIES_ARM: &str = "all";
/// Driver label for a family whose first launch recorded no driver.
pub const UNKNOWN_DRIVER: &str = "unknown";

/// Minimum PR families required in each arm (`treatment` and `control`) before
/// an experiment is marked `comparable` and treatment-minus-control deltas are
/// emitted.
///
/// The gate checks total families per arm and does not separately gate the
/// sample sizes of merged-only metrics (`tokens_per_merged_family`,
/// `revisions_per_merged_pr`, `post_merge_followups_per_merged_pr`,
/// `median_time_to_merge_secs`); those deltas are emitted whenever both arms
/// have a defined value for the metric once the family gate is met.
///
/// At Boss's observed cadence (~160 families/arm/week under a 50/50 split),
/// 15 families per arm represents roughly one working day of traffic and caps
/// single-family rate movement at ~6.7 percentage points, suppressing noisy
/// early deltas in comparison views without hiding an experiment for days.
/// Formal rate-guardrail stop decisions remain at 40 units per arm
/// (`tools/boss/docs/token-experiments.md`).
pub const MIN_COMPARABLE_FAMILIES_PER_ARM: u64 = 15;

const TREATMENT: &str = "treatment";
const CONTROL: &str = "control";

use boss_engine_storage_values::{Enrolment, experiment_enrolment};
mod compact_build;

fn enrolment<'a>(family: &'a FamilyOutcomeRecord, applicable_drivers: Option<&[&str]>) -> Enrolment<'a> {
    experiment_enrolment(&family.launch_arms, family.first_driver.as_deref(), applicable_drivers)
}

/// Fold the families of `experiment` (or every family, when `None`) into
/// per-arm outcomes, with no window bounds or driver filter.
pub fn build_experiment_outcomes(experiment: Option<&str>, families: &[FamilyOutcomeRecord]) -> ExperimentOutcomes {
    build_experiment_outcomes_for_drivers(experiment, None, families, None, None, None)
}

/// Fold the families of `experiment` (or every family, when `None`) into
/// per-arm outcomes, echoing optional `[since_epoch_s, until_epoch_s)` window
/// bounds on the result.
pub fn build_experiment_outcomes_in_window(
    experiment: Option<&str>,
    primary_stage: Option<&str>,
    families: &[FamilyOutcomeRecord],
    since_epoch_s: Option<i64>,
    until_epoch_s: Option<i64>,
) -> ExperimentOutcomes {
    build_experiment_outcomes_for_drivers(experiment, primary_stage, families, None, since_epoch_s, until_epoch_s)
}

/// Options controlling how [`build_experiment_outcomes_with_options`] scopes
/// arms, qualifying families, and per-run stage statistics.
#[derive(Debug, Clone, Default, bon::Builder)]
pub struct ExperimentOutcomesOptions<'a> {
    /// Emergency rollback for the completed-execution verdict sample. The
    /// default excludes live token counters and launch-only coverage gaps.
    #[builder(default)]
    pub legacy_live_verdict: bool,
    #[builder(required, default = None)]
    pub event_records: Option<&'a [boss_engine_storage_values::ExperimentEventRecord]>,
    #[builder(required, default = None)]
    pub guardrail: Option<boss_feature_flags::GuardrailSample>,
    #[builder(required, default = None)]
    pub qualification_source: Option<boss_feature_flags::QualificationSource>,
    pub expected_treatment_share: Option<f64>,
    pub observed_at_epoch_s: Option<i64>,
    pub experiment: Option<&'a str>,
    pub primary_stage: Option<&'a str>,
    pub run_predicate_label: Option<&'a str>,
    #[builder(default)]
    pub has_run_predicate: bool,
    #[builder(default)]
    pub reached_stage: bool,
    pub applicable_drivers: Option<&'a [&'a str]>,
    pub since_epoch_s: Option<i64>,
    pub until_epoch_s: Option<i64>,
    /// Stored quota-weight calibration. When absent, quota-share lines read
    /// as not calibrated.
    pub quota_calibration: Option<&'a QuotaCalibrationReport>,
    /// Kiro credit allowance used by the quota-share Kiro line. When absent
    /// and the arm has Kiro runs, that line reads "allowance not set".
    pub kiro: Option<&'a KiroAllowance>,
}

/// Active stage scope for an experiment with a registered `primary_stage`.
///
/// Stage reach (`qualifying_families`, `--reached-stage`, and
/// `affected_stage_runs`) always counts runs whose pipeline stage equals
/// `primary_stage`; narrow launch-time predicates are tracked separately in
/// `ExperimentHealth` so historical runs and broader stage runs are never
/// misreported as failing to reach the stage.
#[derive(Debug, Clone, Copy)]
struct StageScope<'a> {
    experiment: &'a str,
    primary_stage: &'a str,
    predicate_label: Option<&'a str>,
}

impl<'a> StageScope<'a> {
    fn matching_runs<'f>(&self, family: &'f FamilyOutcomeRecord) -> Vec<&'f CostRunRecord> {
        let post_merge = matches!(self.primary_stage, "post_merge_review" | "post_merge_follow_up")
            .then_some(family.post_merge_runs.as_slice());
        family
            .runs
            .iter()
            .chain(post_merge.into_iter().flatten())
            .filter(|run| run_stage(run) == self.primary_stage)
            .collect()
    }

    fn family_qualifies(&self, family: &FamilyOutcomeRecord) -> bool {
        !self.matching_runs(family).is_empty()
    }

    fn primary_metric(&self) -> boss_feature_flags::ExperimentPrimaryMetric {
        // Callers of ExperimentOutcomesOptions may pair any experiment key
        // with any primary_stage. The headline follows the stage actually
        // being measured, not the registry entry's own focus stage.
        boss_feature_flags::primary_metric_for_stage(self.primary_stage)
    }
}

pub(super) fn resolve_qualification_source(
    options: &ExperimentOutcomesOptions<'_>,
) -> boss_feature_flags::QualificationSource {
    let default = if options.has_run_predicate {
        boss_feature_flags::QualificationSource::ExperimentMatches
    } else {
        boss_feature_flags::QualificationSource::PrimaryStage
    };
    options
        .qualification_source
        .or_else(|| {
            options
                .experiment
                .and_then(boss_feature_flags::experiment_reporting_focus)
                .map(|focus| focus.qualification_source)
        })
        .unwrap_or(default)
}

/// Fold the families of `experiment` (or every family, when `None`) into
/// per-arm outcomes, scoping headline arms, comparability and deltas to
/// `applicable_drivers` when set (`None` means all drivers).
///
/// With an experiment, the arms are `treatment` then `control`, both always
/// present so an empty arm reads as zero families and not as a missing one.
/// Without one, every family is in the single arm [`ALL_FAMILIES_ARM`]:
/// `launch_arms` is not consulted and nothing is excluded.
///
/// `primary_stage` is the pipeline stage the experiment is expected to move
/// (from the experiment registry). It is echoed on the result and its tokens
/// delta is listed first among the per-stage deltas.
pub fn build_experiment_outcomes_for_drivers(
    experiment: Option<&str>,
    primary_stage: Option<&str>,
    families: &[FamilyOutcomeRecord],
    applicable_drivers: Option<&[&str]>,
    since_epoch_s: Option<i64>,
    until_epoch_s: Option<i64>,
) -> ExperimentOutcomes {
    build_experiment_outcomes_with_options(
        families,
        &ExperimentOutcomesOptions {
            experiment,
            primary_stage,
            applicable_drivers,
            since_epoch_s,
            until_epoch_s,
            ..Default::default()
        },
    )
}

/// Full outcomes builder supporting stage/predicate cohort restriction
/// (`reached_stage`), qualifying-family counts alongside totals, and per-run
/// figures for the affected stage.
pub fn build_experiment_outcomes_with_options(
    families: &[FamilyOutcomeRecord],
    options: &ExperimentOutcomesOptions<'_>,
) -> ExperimentOutcomes {
    let experiment = options.experiment;
    let primary_stage = experiment.and(options.primary_stage);
    let stage_scope = match (experiment, primary_stage) {
        (Some(exp), Some(stage)) => Some(StageScope {
            experiment: exp,
            primary_stage: stage,
            predicate_label: options.run_predicate_label,
        }),
        _ => None,
    };
    let reached_stage = options.reached_stage && stage_scope.is_some();
    let scoped_drivers = experiment.and(options.applicable_drivers);
    let (mut mixed, mut stopped, mut not_enrolled, mut not_applicable, mut not_recorded) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut not_eligible, mut unsplit) = (0u64, 0u64);
    let arm_labels: &[&str] = if experiment.is_some() {
        &[TREATMENT, CONTROL]
    } else {
        &[ALL_FAMILIES_ARM]
    };
    let mut excluded = BTreeMap::new();
    let mut cohorts: BTreeMap<&str, Vec<&FamilyOutcomeRecord>> =
        arm_labels.iter().map(|arm| (*arm, Vec::new())).collect();
    for family in families {
        if let Some(reason) = family.exclusion.as_deref() {
            let arm = match enrolment(family, scoped_drivers) {
                Enrolment::Arm(arm) => arm,
                Enrolment::NotApplicable => "not_applicable",
                Enrolment::NotEligible => "not_eligible",
                Enrolment::Unsplit => "unsplit",
                Enrolment::NotEnrolled => "not_enrolled",
                Enrolment::NotRecorded => "not_recorded",
                Enrolment::Mixed => "mixed",
                Enrolment::Stopped => "stopped",
            };
            let driver = family.first_driver.as_deref().unwrap_or(UNKNOWN_DRIVER);
            *excluded.entry((reason, arm, driver)).or_insert(0u64) += 1;
            continue;
        }
        if experiment.is_none() {
            cohorts.entry(ALL_FAMILIES_ARM).or_default().push(family);
            continue;
        }
        match enrolment(family, scoped_drivers) {
            Enrolment::NotEnrolled => not_enrolled += 1,
            Enrolment::NotRecorded => not_recorded += 1,
            Enrolment::NotApplicable => not_applicable += 1,
            Enrolment::NotEligible => not_eligible += 1,
            Enrolment::Unsplit => unsplit += 1,
            Enrolment::Mixed => mixed += 1,
            Enrolment::Stopped => stopped += 1,
            // An arm this build does not know (a future arm value) is not a
            // family it can compare, so it is counted with the mixed ones.
            Enrolment::Arm(arm) => match cohorts.get_mut(arm) {
                Some(cohort) => cohort.push(family),
                None => mixed += 1,
            },
        }
    }
    let arms: Vec<ArmOutcomes> = arm_labels
        .iter()
        .map(|arm| {
            arm_outcomes(
                arm,
                &cohorts[arm],
                stage_scope,
                reached_stage,
                options.quota_calibration,
                options.kiro,
                experiment.is_some(),
            )
        })
        .collect();
    let (quota_share_deltas, kiro_quota_share_delta) = if experiment.is_some() && arms.len() == 2 {
        quota_share::deltas(
            scoped_merged(&cohorts[TREATMENT], stage_scope, reached_stage),
            scoped_merged(&cohorts[CONTROL], stage_scope, reached_stage),
            options.quota_calibration,
            options.kiro,
        )
    } else {
        (Vec::new(), None)
    };
    let (comparable, not_comparable_reason, deltas, estimated_usd_not_comparable_reason) = if experiment.is_some() {
        let treatment = &arms[0].outcomes;
        let control = &arms[1].outcomes;
        match comparability_shortfall(treatment.families, control.families, reached_stage) {
            None => {
                let cost_reason = cost::cost_delta_shortfall(treatment, control);
                (
                    true,
                    None,
                    Some(compute_deltas(treatment, control, primary_stage)),
                    cost_reason,
                )
            }
            Some(reason) => (false, Some(reason), None, None),
        }
    } else {
        (false, None, None, None)
    };
    let by_driver = if experiment.is_some() {
        driver_comparisons(&arms[0].by_driver, &arms[1].by_driver, primary_stage, reached_stage)
    } else {
        Vec::new()
    };
    let applicable_driver_list: Vec<String> = scoped_drivers
        .map(|drivers| drivers.iter().map(|driver| (*driver).to_owned()).collect())
        .unwrap_or_default();
    let qualification_recorded_since =
        experiment.and_then(|_| resolve_qualification_source(options).recorded_since_utc());
    let mut report_notes = notes(
        experiment,
        stage_scope,
        reached_stage,
        scoped_drivers,
        options.since_epoch_s.is_some() || options.until_epoch_s.is_some(),
        qualification_recorded_since,
    );
    if experiment == Some(boss_feature_flags::flags::compact_build_output_v1::COMPACT_BUILD_OUTPUT_EXPERIMENT) {
        report_notes.extend(compact_build::notes(&cohorts));
    }
    for ((reason, arm, driver), count) in excluded {
        report_notes.push(format!(
            "Left out before PR outcomes: {reason}, arm={arm}, first_driver={driver}: {count} families."
        ));
    }
    report_notes.extend(
        arms.iter()
            .filter_map(|arm| cost::left_out_note(&arm.arm, &arm.outcomes)),
    );
    ExperimentOutcomes::builder()
        .maybe_health(experiment.map(|_| health::build(families, options, stage_scope, &arms)))
        .maybe_experiment(experiment.map(str::to_owned))
        .maybe_primary_stage(primary_stage.map(str::to_owned))
        .maybe_run_predicate_label(stage_scope.and_then(|s| s.predicate_label).map(str::to_owned))
        .reached_stage(reached_stage)
        .applicable_drivers(applicable_driver_list)
        .maybe_since_epoch_s(options.since_epoch_s)
        .maybe_until_epoch_s(options.until_epoch_s)
        .arms(arms)
        .mixed_families(mixed)
        .stopped_families(stopped)
        .not_enrolled_families(not_enrolled)
        .not_applicable_families(not_applicable)
        .not_eligible_families(not_eligible)
        .unsplit_families(unsplit)
        .not_recorded_families(not_recorded)
        .comparable(comparable)
        .min_comparable_families(MIN_COMPARABLE_FAMILIES_PER_ARM)
        .maybe_not_comparable_reason(not_comparable_reason)
        .maybe_deltas(deltas)
        .pricing_table_as_of(boss_cost_pricing::PRICING_TABLE_AS_OF)
        .maybe_estimated_usd_not_comparable_reason(estimated_usd_not_comparable_reason)
        .by_driver(by_driver)
        .quota_share_deltas(quota_share_deltas)
        .maybe_kiro_quota_share_delta(kiro_quota_share_delta)
        .notes(report_notes)
        .build()
}

fn plural_families(count: u64, qualifying: bool) -> String {
    let noun_sg = if qualifying { "qualifying family" } else { "family" };
    let noun_pl = if qualifying { "qualifying families" } else { "families" };
    if count == 1 {
        format!("1 {noun_sg}")
    } else {
        format!("{count} {noun_pl}")
    }
}

fn comparability_shortfall(treatment: u64, control: u64, qualifying: bool) -> Option<String> {
    let min = MIN_COMPARABLE_FAMILIES_PER_ARM;
    match (treatment < min, control < min) {
        (false, false) => None,
        (true, false) => Some(format!(
            "treatment has {}; need {min}",
            plural_families(treatment, qualifying)
        )),
        (false, true) => Some(format!(
            "control has {}; need {min}",
            plural_families(control, qualifying)
        )),
        (true, true) => Some(format!(
            "treatment has {} and control has {}; need {min} per arm",
            plural_families(treatment, qualifying),
            plural_families(control, qualifying),
        )),
    }
}

fn delta(treatment: Option<f64>, control: Option<f64>) -> Option<f64> {
    Some(treatment? - control?)
}

fn comparable_delta(comparable: bool, treatment: Option<f64>, control: Option<f64>) -> Option<f64> {
    if comparable { delta(treatment, control) } else { None }
}

/// Compute treatment-minus-control deltas once [`comparability_shortfall`]
/// passes.
///
/// Individual merged-only deltas (`tokens_per_merged_family`,
/// `revisions_per_merged_pr`, `post_merge_followups_per_merged_pr`,
/// `median_time_to_merge_secs`) are emitted whenever both arms have a defined
/// metric value, even if an arm has fewer than `MIN_COMPARABLE_FAMILIES_PER_ARM`
/// merged families.
fn compute_deltas(
    treatment: &FamilyOutcomeMetrics,
    control: &FamilyOutcomeMetrics,
    primary_stage: Option<&str>,
) -> ExperimentOutcomeDeltas {
    let cost_comparable = cost::cost_delta_shortfall(treatment, control).is_none();
    let affected_stage_runs = match (&treatment.affected_stage_runs, &control.affected_stage_runs) {
        (Some(t), Some(c)) => {
            let stage_cost_reason = cost::affected_stage_cost_delta_shortfall(t, c);
            let stage_cost_comparable = stage_cost_reason.is_none();
            Some(
                AffectedStageRunDeltas::builder()
                    .maybe_mean_tokens_per_run(delta(t.mean_tokens_per_run, c.mean_tokens_per_run))
                    .maybe_median_tokens_per_run(delta(t.median_tokens_per_run, c.median_tokens_per_run))
                    .maybe_runs_per_qualifying_family(delta(t.runs_per_qualifying_family, c.runs_per_qualifying_family))
                    .maybe_mean_estimated_usd_per_run(comparable_delta(
                        stage_cost_comparable,
                        t.mean_estimated_usd_per_run,
                        c.mean_estimated_usd_per_run,
                    ))
                    .maybe_median_estimated_usd_per_run(comparable_delta(
                        stage_cost_comparable,
                        t.median_estimated_usd_per_run,
                        c.median_estimated_usd_per_run,
                    ))
                    .maybe_estimated_usd_not_comparable_reason(stage_cost_reason)
                    .build(),
            )
        }
        _ => None,
    };
    ExperimentOutcomeDeltas::builder()
        .maybe_escapes(escape::deltas(treatment.escapes.as_ref(), control.escapes.as_ref()))
        .maybe_median_tokens_per_merged_family(delta(
            treatment.median_tokens_per_merged_family,
            control.median_tokens_per_merged_family,
        ))
        .maybe_trimmed_mean_tokens_per_merged_family(delta(
            treatment.trimmed_mean_tokens_per_merged_family,
            control.trimmed_mean_tokens_per_merged_family,
        ))
        .stage_tokens(stage_deltas(treatment, control, primary_stage, cost_comparable))
        .maybe_affected_stage_runs(affected_stage_runs)
        .maybe_merge_rate(delta(treatment.merge_rate, control.merge_rate))
        .maybe_first_attempt_ci_pass_rate(delta(
            treatment.first_attempt_ci_pass_rate,
            control.first_attempt_ci_pass_rate,
        ))
        .maybe_ci_fix_loops_per_family(delta(
            treatment.ci_fix_loops_per_family,
            control.ci_fix_loops_per_family,
        ))
        .maybe_median_ci_fix_loops_per_family(delta(
            treatment.median_ci_fix_loops_per_family,
            control.median_ci_fix_loops_per_family,
        ))
        .maybe_median_time_to_merge_secs(delta(
            treatment.median_time_to_merge_secs,
            control.median_time_to_merge_secs,
        ))
        .maybe_median_time_to_ready_secs(delta(
            treatment.median_time_to_ready_secs,
            control.median_time_to_ready_secs,
        ))
        .maybe_revisions_per_family(delta(treatment.revisions_per_family, control.revisions_per_family))
        .maybe_revisions_per_merged_pr(delta(
            treatment.revisions_per_merged_pr,
            control.revisions_per_merged_pr,
        ))
        .maybe_review_batches_per_pr(delta(treatment.review_batches_per_pr, control.review_batches_per_pr))
        .maybe_review_findings_per_pr(delta(treatment.review_findings_per_pr, control.review_findings_per_pr))
        .maybe_review_findings_per_review(delta(
            treatment.review_findings_per_review,
            control.review_findings_per_review,
        ))
        .maybe_post_merge_followups_per_merged_pr(delta(
            treatment.post_merge_followups_per_merged_pr,
            control.post_merge_followups_per_merged_pr,
        ))
        .maybe_post_merge_findings_per_review(delta(
            treatment.post_merge_findings_per_review,
            control.post_merge_findings_per_review,
        ))
        .maybe_post_merge_followups_confirmed_per_merged_pr(delta(
            treatment.post_merge_followups_confirmed_per_merged_pr,
            control.post_merge_followups_confirmed_per_merged_pr,
        ))
        .maybe_post_merge_followups_rejected_per_merged_pr(delta(
            treatment.post_merge_followups_rejected_per_merged_pr,
            control.post_merge_followups_rejected_per_merged_pr,
        ))
        .maybe_tokens_per_merged_family(delta(
            treatment.tokens_per_merged_family,
            control.tokens_per_merged_family,
        ))
        .maybe_output_tokens_per_merged_family(delta(
            treatment.output_tokens_per_merged_family,
            control.output_tokens_per_merged_family,
        ))
        .maybe_cache_read_tokens_per_merged_family(delta(
            treatment.cache_read_tokens_per_merged_family,
            control.cache_read_tokens_per_merged_family,
        ))
        .maybe_input_tokens_per_merged_family(delta(
            treatment.input_tokens_per_merged_family,
            control.input_tokens_per_merged_family,
        ))
        .maybe_cache_creation_tokens_per_merged_family(delta(
            treatment.cache_creation_tokens_per_merged_family,
            control.cache_creation_tokens_per_merged_family,
        ))
        .maybe_estimated_usd_per_merged_family(comparable_delta(
            cost_comparable,
            treatment.estimated_usd_per_merged_family,
            control.estimated_usd_per_merged_family,
        ))
        .maybe_median_estimated_usd_per_merged_family(comparable_delta(
            cost_comparable,
            treatment.median_estimated_usd_per_merged_family,
            control.median_estimated_usd_per_merged_family,
        ))
        .maybe_trimmed_mean_estimated_usd_per_merged_family(comparable_delta(
            cost_comparable,
            treatment.trimmed_mean_estimated_usd_per_merged_family,
            control.trimmed_mean_estimated_usd_per_merged_family,
        ))
        .maybe_tokens_per_ci_fix_run(delta(treatment.tokens_per_ci_fix_run, control.tokens_per_ci_fix_run))
        .maybe_median_ci_fix_wall_secs(delta(
            treatment.median_ci_fix_wall_secs,
            control.median_ci_fix_wall_secs,
        ))
        .maybe_next_ci_green_rate(delta(treatment.next_ci_green_rate, control.next_ci_green_rate))
        .maybe_ci_fix_bandaid_rate(delta(treatment.ci_fix_bandaid_rate, control.ci_fix_bandaid_rate))
        .build()
}

/// Per-driver comparability and deltas, applying the same gate and delta rule
/// as the overall comparison to each driver cohort. A driver present in only
/// one arm has zero families in the other and so is not comparable.
fn driver_comparisons(
    treatment: &[DriverOutcomes],
    control: &[DriverOutcomes],
    primary_stage: Option<&str>,
    reached_stage: bool,
) -> Vec<DriverComparison> {
    let treatment: BTreeMap<&str, &FamilyOutcomeMetrics> =
        treatment.iter().map(|d| (d.driver.as_str(), &d.outcomes)).collect();
    let control: BTreeMap<&str, &FamilyOutcomeMetrics> =
        control.iter().map(|d| (d.driver.as_str(), &d.outcomes)).collect();
    let drivers: BTreeSet<&str> = treatment.keys().chain(control.keys()).copied().collect();
    drivers
        .into_iter()
        .map(|driver| {
            let t = treatment.get(driver).copied();
            let c = control.get(driver).copied();
            let shortfall =
                comparability_shortfall(t.map_or(0, |m| m.families), c.map_or(0, |m| m.families), reached_stage);
            let (deltas, estimated_usd_not_comparable_reason) = match (shortfall.as_ref(), t, c) {
                (None, Some(t), Some(c)) => (
                    Some(compute_deltas(t, c, primary_stage)),
                    cost::cost_delta_shortfall(t, c),
                ),
                _ => (None, None),
            };
            DriverComparison {
                driver: driver.to_owned(),
                comparable: shortfall.is_none(),
                not_comparable_reason: shortfall,
                deltas,
                estimated_usd_not_comparable_reason,
            }
        })
        .collect()
}

/// Per-stage treatment-minus-control token and estimated-cost deltas, the
/// primary stage first and the rest in `pipeline_stage` order. Only stages
/// either arm ran appear. A stage one arm never ran counts as zero there,
/// provided that arm has a fully measured (or fully priced) merged family at
/// all; otherwise the figure is `None`.
fn stage_deltas(
    treatment: &FamilyOutcomeMetrics,
    control: &FamilyOutcomeMetrics,
    primary_stage: Option<&str>,
    cost_comparable: bool,
) -> Vec<StageTokensDelta> {
    let measured = |metrics: &FamilyOutcomeMetrics| metrics.tokens_per_merged_family.is_some();
    let priced = |metrics: &FamilyOutcomeMetrics| metrics.estimated_usd_per_merged_family.is_some();
    let figures = |metrics: &FamilyOutcomeMetrics, stage: &str| -> (Option<f64>, Option<f64>) {
        if !measured(metrics) {
            return (None, None);
        }
        match metrics.stage_tokens.iter().find(|entry| entry.stage == stage) {
            Some(entry) => (
                entry.mean_tokens_per_merged_family,
                entry.median_tokens_per_merged_family,
            ),
            None => (Some(0.0), Some(0.0)),
        }
    };
    let usd_figures = |metrics: &FamilyOutcomeMetrics, stage: &str| -> (Option<f64>, Option<f64>) {
        if !priced(metrics) {
            return (None, None);
        }
        match metrics.stage_tokens.iter().find(|entry| entry.stage == stage) {
            Some(entry) => (
                entry.mean_estimated_usd_per_merged_family,
                entry.median_estimated_usd_per_merged_family,
            ),
            None => (Some(0.0), Some(0.0)),
        }
    };
    let ran = |stage: &str| {
        [treatment, control]
            .iter()
            .any(|metrics| metrics.stage_tokens.iter().any(|entry| entry.stage == stage))
    };
    let primary = primary_stage.filter(|stage| ran(stage));
    primary
        .into_iter()
        .chain(
            PIPELINE_STAGES
                .iter()
                .copied()
                .filter(|stage| Some(*stage) != primary && ran(stage)),
        )
        .map(|stage| {
            let (treatment_mean, treatment_median) = figures(treatment, stage);
            let (control_mean, control_median) = figures(control, stage);
            let (treatment_mean_usd, treatment_median_usd) = usd_figures(treatment, stage);
            let (control_mean_usd, control_median_usd) = usd_figures(control, stage);
            StageTokensDelta {
                stage: stage.to_owned(),
                mean_tokens_per_merged_family: delta(treatment_mean, control_mean),
                median_tokens_per_merged_family: delta(treatment_median, control_median),
                mean_estimated_usd_per_merged_family: comparable_delta(
                    cost_comparable,
                    treatment_mean_usd,
                    control_mean_usd,
                ),
                median_estimated_usd_per_merged_family: comparable_delta(
                    cost_comparable,
                    treatment_median_usd,
                    control_median_usd,
                ),
            }
        })
        .collect()
}

fn arm_outcomes(
    arm: &str,
    cohort: &[&FamilyOutcomeRecord],
    stage_scope: Option<StageScope<'_>>,
    reached_stage: bool,
    calibration: Option<&QuotaCalibrationReport>,
    kiro: Option<&KiroAllowance>,
    experiment_read: bool,
) -> ArmOutcomes {
    let (quota_share, kiro_quota_share) =
        quota_share::for_arm(scoped_merged(cohort, stage_scope, reached_stage), calibration, kiro);
    ArmOutcomes {
        arm: arm.to_owned(),
        outcomes: metrics_scoped(cohort, stage_scope, reached_stage, experiment_read),
        by_driver: by_driver_scoped(cohort, stage_scope, reached_stage, experiment_read),
        quota_share,
        kiro_quota_share,
    }
}

fn scoped_merged<'a>(
    enrolled: &'a [&'a FamilyOutcomeRecord],
    stage_scope: Option<StageScope<'_>>,
    reached_stage: bool,
) -> Vec<&'a FamilyOutcomeRecord> {
    let cohort: Vec<&FamilyOutcomeRecord> = if reached_stage && let Some(scope) = stage_scope {
        enrolled
            .iter()
            .copied()
            .filter(|family| scope.family_qualifies(family))
            .collect()
    } else {
        enrolled.to_vec()
    };
    cohort.into_iter().filter(|family| family.merged).collect()
}

pub(super) fn by_driver(cohort: &[&FamilyOutcomeRecord]) -> Vec<DriverOutcomes> {
    by_driver_scoped(cohort, None, false, false)
}

fn by_driver_scoped(
    cohort: &[&FamilyOutcomeRecord],
    stage_scope: Option<StageScope<'_>>,
    reached_stage: bool,
    experiment_read: bool,
) -> Vec<DriverOutcomes> {
    let mut grouped: BTreeMap<&str, Vec<&FamilyOutcomeRecord>> = BTreeMap::new();
    for family in cohort {
        grouped
            .entry(family.first_driver.as_deref().unwrap_or(UNKNOWN_DRIVER))
            .or_default()
            .push(family);
    }
    grouped
        .into_iter()
        .map(|(driver, families)| DriverOutcomes {
            driver: driver.to_owned(),
            outcomes: metrics_scoped(&families, stage_scope, reached_stage, experiment_read),
        })
        .collect()
}

pub(super) fn metrics(cohort: &[&FamilyOutcomeRecord]) -> FamilyOutcomeMetrics {
    metrics_scoped(cohort, None, false, false)
}

fn metrics_scoped(
    enrolled: &[&FamilyOutcomeRecord],
    stage_scope: Option<StageScope<'_>>,
    reached_stage: bool,
    experiment_read: bool,
) -> FamilyOutcomeMetrics {
    let (enrolled_families, qualifying_families, affected_stage_runs, qualifying_storage);
    let cohort: &[&FamilyOutcomeRecord] = if let Some(scope) = stage_scope {
        let qualifying: Vec<&FamilyOutcomeRecord> = enrolled
            .iter()
            .copied()
            .filter(|family| scope.family_qualifies(family))
            .collect();
        enrolled_families = Some(enrolled.len() as u64);
        qualifying_families = Some(qualifying.len() as u64);
        affected_stage_runs = Some(cost::affected_stage_run_stats(&qualifying, scope));
        qualifying_storage = qualifying;
        if reached_stage { &qualifying_storage } else { enrolled }
    } else {
        enrolled_families = None;
        qualifying_families = None;
        affected_stage_runs = None;
        enrolled
    };

    let families = cohort.len() as u64;
    let observed = cohort.iter().filter(|family| family.first_ci.is_some()).count() as u64;
    let passes = cohort.iter().filter(|family| family.first_ci == Some(true)).count() as u64;
    let merged: Vec<&FamilyOutcomeRecord> = cohort.iter().copied().filter(|family| family.merged).collect();
    let merged_families = merged.len() as u64;
    let ci_fix_loops: u64 = cohort.iter().map(|family| family.ci_fix_loops).sum();
    let mut ci_fix_counts: Vec<i64> = cohort
        .iter()
        .map(|family| i64::try_from(family.ci_fix_loops).unwrap_or(i64::MAX))
        .collect();
    let revisions_all: u64 = cohort.iter().map(|family| family.revisions).sum();
    let revisions_before_merge: u64 = merged.iter().map(|family| family.revisions).sum();
    let followups = merged.iter().map(|family| family.followups).sum();
    let post_merge_reviews: u64 = merged.iter().map(|family| family.post_merge_reviews).sum();
    let post_merge_findings: u64 = merged.iter().map(|family| family.post_merge_findings).sum();
    let post_merge_followups_confirmed: u64 = merged.iter().map(|family| family.post_merge_followups_confirmed).sum();
    let post_merge_followups_rejected: u64 = merged.iter().map(|family| family.post_merge_followups_rejected).sum();
    let review_batches = cohort.iter().map(|family| family.review_batches).sum();
    let findings = cohort.iter().map(|family| family.findings).sum();
    let accepted_reviews = cohort.iter().map(|family| family.accepted_reviews).sum();
    let mut time_to_merge_secs: Vec<i64> = merged
        .iter()
        .filter_map(|family| {
            let opened = family.opened_at_epoch_s?;
            let merged_at = family.merged_at_epoch_s?;
            merged_at.checked_sub(opened).filter(|&secs| secs >= 0)
        })
        .collect();
    // Start-to-ready needs no merge, so it covers open families too.
    let mut time_to_ready_secs: Vec<i64> = cohort
        .iter()
        .filter_map(|family| {
            let opened = family.opened_at_epoch_s?;
            let ready = family.first_green_at_epoch_s?;
            ready.checked_sub(opened).filter(|&secs| secs >= 0)
        })
        .collect();

    let mut cost = RunFold::default();
    let mut gaps = BTreeSet::new();
    let (mut measured_tokens, mut measured_families) = (0u64, 0u64);
    let (mut measured_output_tokens, mut measured_output_families) = (0u64, 0u64);
    let (mut measured_cache_read_tokens, mut measured_cache_read_families) = (0u64, 0u64);
    let (mut measured_input_tokens, mut measured_input_families) = (0u64, 0u64);
    let (mut measured_cache_creation_tokens, mut measured_cache_creation_families) = (0u64, 0u64);
    let (mut cache_creation_not_provided, mut credit_billed_families) = (0u64, 0u64);
    // Each fully measured family's tokens, in total and by pipeline stage.
    let mut family_tokens: Vec<i64> = Vec::new();
    let mut family_stage_tokens: Vec<BTreeMap<&'static str, i64>> = Vec::new();
    for family in &merged {
        for run in &family.runs {
            fold_record(&mut cost, run, false, &mut gaps);
        }
        let measured = measure_family_or_gap(family);
        credit_billed_families += u64::from(matches!(measured, Err(FamilyTokenGap::CreditBilled)));
        if let Ok(MeasuredFamily {
            measurement: one,
            stage_tokens,
            cache_creation_gap_is_driver_limit,
        }) = measured
        {
            measured_tokens += one.total_tokens as u64;
            measured_families += 1;
            if let Some(output) = one.output_tokens.and_then(|v| u64::try_from(v).ok()) {
                measured_output_tokens += output;
                measured_output_families += 1;
            }
            if let Some(cache_read) = one.cache_read_tokens.and_then(|v| u64::try_from(v).ok()) {
                measured_cache_read_tokens += cache_read;
                measured_cache_read_families += 1;
            }
            if let Some(input) = one.input_tokens.and_then(|v| u64::try_from(v).ok()) {
                measured_input_tokens += input;
                measured_input_families += 1;
            }
            if let Some(cache_creation) = one.cache_creation_tokens.and_then(|v| u64::try_from(v).ok()) {
                measured_cache_creation_tokens += cache_creation;
                measured_cache_creation_families += 1;
            } else if cache_creation_gap_is_driver_limit {
                cache_creation_not_provided += 1;
            }
            family_tokens.push(one.total_tokens);
            family_stage_tokens.push(stage_tokens);
        }
    }
    let arm_cost = cost::fold_arm_cost(cohort, &merged);
    let stage_tokens = stage_token_rows(&family_stage_tokens, &arm_cost.family_stage_usd);
    let family_usd = arm_cost.family_usd;
    // Credit-billed families have no token classes; they are counted apart.
    let token_billed_merged = merged_families - credit_billed_families;
    FamilyOutcomeMetrics::builder()
        .families(families)
        .maybe_enrolled_families(enrolled_families)
        .maybe_qualifying_families(qualifying_families)
        .maybe_affected_stage_runs(affected_stage_runs)
        .merged_families(merged_families)
        .maybe_merge_rate(ratio(merged_families, families))
        .ci_observed_families(observed)
        .first_attempt_ci_passes(passes)
        .ci_fix_loops(ci_fix_loops)
        .revisions_before_merge(revisions_before_merge)
        .revisions(revisions_all)
        .review_batches(review_batches)
        .review_findings(findings)
        .post_merge_reviews(post_merge_reviews)
        .post_merge_findings(post_merge_findings)
        .post_merge_followups(followups)
        .post_merge_followups_confirmed(post_merge_followups_confirmed)
        .post_merge_followups_rejected(post_merge_followups_rejected)
        .maybe_escapes(experiment_read.then(|| escape::fold(&merged)))
        .merged_cost(cost.finish())
        .maybe_first_attempt_ci_pass_rate(ratio(passes, observed))
        .maybe_ci_fix_loops_per_family(ratio(ci_fix_loops, families))
        .maybe_median_ci_fix_loops_per_family(median(&mut ci_fix_counts))
        .maybe_median_time_to_merge_secs(median(&mut time_to_merge_secs))
        .maybe_median_time_to_ready_secs(median(&mut time_to_ready_secs))
        .maybe_revisions_per_family(ratio(revisions_all, families))
        .maybe_revisions_per_merged_pr(ratio(revisions_before_merge, merged_families))
        .maybe_review_batches_per_pr(ratio(review_batches, families))
        .maybe_review_findings_per_pr(ratio(findings, families))
        .maybe_review_findings_per_review(ratio(findings, accepted_reviews))
        .maybe_post_merge_followups_per_merged_pr(ratio(followups, merged_families))
        .maybe_post_merge_findings_per_review(ratio(post_merge_findings, post_merge_reviews))
        .maybe_post_merge_followups_confirmed_per_merged_pr(ratio(post_merge_followups_confirmed, merged_families))
        .maybe_post_merge_followups_rejected_per_merged_pr(ratio(post_merge_followups_rejected, merged_families))
        .maybe_tokens_per_merged_family(ratio(measured_tokens, measured_families))
        .maybe_median_tokens_per_merged_family(median(&mut family_tokens.clone()))
        .maybe_trimmed_mean_tokens_per_merged_family(trimmed_mean(&mut family_tokens, TRIM_EACH_SIDE))
        .stage_tokens(stage_tokens)
        .review_round_tokens(review_rounds::fold(&merged))
        .merged_families_tokens_unmeasured(token_billed_merged - measured_families)
        .merged_families_tokens_credit_billed(credit_billed_families)
        .maybe_output_tokens_per_merged_family(ratio(measured_output_tokens, measured_output_families))
        .merged_families_output_tokens_unmeasured(token_billed_merged - measured_output_families)
        .maybe_cache_read_tokens_per_merged_family(ratio(measured_cache_read_tokens, measured_cache_read_families))
        .merged_families_cache_read_tokens_unmeasured(token_billed_merged - measured_cache_read_families)
        .maybe_input_tokens_per_merged_family(ratio(measured_input_tokens, measured_input_families))
        .merged_families_input_tokens_unmeasured(token_billed_merged - measured_input_families)
        .maybe_cache_creation_tokens_per_merged_family(ratio(
            measured_cache_creation_tokens,
            measured_cache_creation_families,
        ))
        .merged_families_cache_creation_tokens_unmeasured(
            token_billed_merged - measured_cache_creation_families - cache_creation_not_provided,
        )
        .merged_families_cache_creation_tokens_not_provided(cache_creation_not_provided)
        .merged_families_credit_billed(arm_cost.merged_families_credit_billed)
        .maybe_estimated_usd_per_merged_family(cost::mean(&family_usd))
        .maybe_median_estimated_usd_per_merged_family(cost::median_f64(&family_usd))
        .maybe_trimmed_mean_estimated_usd_per_merged_family(cost::trimmed_mean_f64(&family_usd))
        .merged_families_cost_unpriced(arm_cost.merged_families_cost_unpriced)
        .priced_runs(arm_cost.runs.priced.len() as u64)
        .unpriced_runs(arm_cost.runs.unpriced)
        .credit_billed_runs(arm_cost.runs.credit_billed)
        .never_launched_runs(arm_cost.runs.never_launched)
        .ci_fix_attempts(cohort.iter().map(|family| family.ci_fix_attempts).sum())
        .ci_fix_bandaid_measured(cohort.iter().map(|family| family.ci_fix_bandaid_measured).sum())
        .ci_fix_bandaid_unavailable(cohort.iter().map(|family| family.ci_fix_bandaid_unavailable).sum())
        .ci_fix_unobserved(cohort.iter().map(|family| family.ci_fix_unobserved).sum())
        .ci_fix_retriggers(cohort.iter().map(|family| family.ci_fix_retriggers).sum())
        .ci_fix_rebases(cohort.iter().map(|family| family.ci_fix_rebases).sum())
        .ci_fix_no_push(cohort.iter().map(|family| family.ci_fix_no_push).sum())
        .ci_fix_fallbacks(cohort.iter().map(|family| family.ci_fix_fallbacks).sum())
        .maybe_ci_fix_bandaid_rate(ratio(
            cohort.iter().map(|f| f.ci_fix_bandaid_detected).sum(),
            cohort.iter().map(|f| f.ci_fix_bandaid_measured).sum(),
        ))
        .maybe_tokens_per_ci_fix_run({
            let tokens: u64 = cohort
                .iter()
                .flat_map(|family| family.ci_fix_run_tokens.iter())
                .map(|&t| t as u64)
                .sum();
            let runs = cohort.iter().map(|family| family.ci_fix_run_tokens.len() as u64).sum();
            ratio(tokens, runs)
        })
        .maybe_median_ci_fix_wall_secs({
            let mut walls: Vec<i64> = cohort
                .iter()
                .flat_map(|family| family.ci_fix_run_wall_ms.iter().copied())
                .collect();
            median(&mut walls).map(|ms| ms / 1000.0)
        })
        .maybe_next_ci_green_rate({
            let succeeded: u64 = cohort.iter().map(|family| family.ci_fix_succeeded).sum();
            let attempts: u64 = cohort.iter().map(|family| family.ci_fix_attempts).sum();
            ratio(succeeded, attempts)
        })
        .build()
}

/// The fraction of families dropped from each end for the trimmed mean.
const TRIM_EACH_SIDE: f64 = 0.1;

/// The pipeline stage a run belongs to: the one the family outcome read
/// resolved, else what its execution kind alone says.
fn run_stage(run: &CostRunRecord) -> &'static str {
    match run.pipeline_stage.as_deref() {
        Some(stage) => PIPELINE_STAGES
            .iter()
            .copied()
            .find(|known| *known == stage)
            .unwrap_or_else(|| pipeline_stage_of(&run.execution_kind, None, None)),
        None => pipeline_stage_of(&run.execution_kind, None, None),
    }
}

/// Per-stage rows over the fully measured (and fully priced) families, one map
/// per family. A family that ran nothing in a stage counts as zero there, so
/// the stage means add up to the family mean. Only stages some family ran
/// appear, in `pipeline_stage` order.
fn stage_token_rows(
    families: &[BTreeMap<&'static str, i64>],
    usd_families: &[BTreeMap<&'static str, f64>],
) -> Vec<StageTokens> {
    PIPELINE_STAGES
        .iter()
        .filter(|stage| families.iter().any(|family| family.contains_key(*stage)))
        .map(|stage| {
            let mut per_family: Vec<i64> = families
                .iter()
                .map(|family| family.get(stage).copied().unwrap_or(0))
                .collect();
            let total: i64 = per_family.iter().sum();
            let (mean_usd, median_usd) = if usd_families.is_empty() {
                (None, None)
            } else {
                let per_family_usd: Vec<f64> = usd_families
                    .iter()
                    .map(|family| family.get(stage).copied().unwrap_or(0.0))
                    .collect();
                (cost::mean(&per_family_usd), cost::median_f64(&per_family_usd))
            };
            StageTokens::builder()
                .stage(*stage)
                .total_tokens(total as u64)
                .maybe_mean_tokens_per_merged_family(ratio(total as u64, per_family.len() as u64))
                .maybe_median_tokens_per_merged_family(median(&mut per_family))
                .maybe_mean_estimated_usd_per_merged_family(mean_usd)
                .maybe_median_estimated_usd_per_merged_family(median_usd)
                .build()
        })
        .collect()
}

fn ratio(numerator: u64, denominator: u64) -> Option<f64> {
    (denominator != 0).then(|| numerator as f64 / denominator as f64)
}

fn notes(
    experiment: Option<&str>,
    stage_scope: Option<StageScope<'_>>,
    reached_stage: bool,
    applicable_drivers: Option<&[&str]>,
    windowed: bool,
    qualification_recorded_since: Option<&str>,
) -> Vec<String> {
    let mut notes = Vec::new();
    match experiment {
        Some(_) => {
            notes.push("A PR family is in the arm its first launched execution that recorded the experiment drew. Families with conflicting or partial arms are mixed; families with any stopped execution are stopped; families whose launches all recorded arm sets without the key are not enrolled; families first launched on an inapplicable driver (or recording `not_applicable`) are not applicable; families with missing or unreadable launch arm data and no recorded arm are not recorded. All five are left out of the arms and counted.".into());
            if let Some(drivers) = applicable_drivers {
                notes.push(format!(
                    "Driver-scoped experiment (applicable drivers: {}): headline arms, the comparability gate and treatment-minus-control deltas include only families first launched on an applicable driver; historical families on other drivers are excluded at read time and counted as not applicable.",
                    drivers.join(", ")
                ));
            }
            if reached_stage && let Some(scope) = stage_scope {
                notes.push(format!(
                    "Restricted to qualifying families: a family qualifies in either arm if it has at least one run in stage `{}`. All metrics, per-driver rows, and the {MIN_COMPARABLE_FAMILIES_PER_ARM}-family-per-arm gate count qualifying families only; enrolled totals are shown alongside.",
                    scope.primary_stage
                ));
            } else {
                notes.push(format!(
                    "Treatment-minus-control deltas are emitted only once both arms reach {MIN_COMPARABLE_FAMILIES_PER_ARM} families. That gate counts all families per arm and does not separately gate merged-only metric sample sizes."
                ));
            }
        }
        None => {
            notes.push("Every PR family whose first launch the family outcome ledger saw is in one arm. Families that launched before the ledger opened are not tracked.".into());
        }
    }
    if let Some(scope) = stage_scope {
        let stage = scope.primary_stage;
        notes.push("Stage table rows include only merged families with measured, non-credit-billed runs in every stage, so their totals partition the whole-family total. Stage verdicts use coverage only in the headline stage and can include additional families whose other stages are unmeasured or credit-billed; their means and family counts can therefore differ from the table.".into());
        notes.push(format!(
            "The experiment's primary stage is `{stage}`; its tokens delta is listed first. A whole-family total is dominated by stages the experiment does not touch, so read the primary stage and the median before the mean."
        ));
        if let Some(label) = scope.predicate_label {
            match qualification_recorded_since {
                Some(since) => notes.push(format!(
                    "Run-level predicate (`{label}`): launch-time predicate qualification is tracked separately in sample health (independent of arm; qualification not recorded before {since}); stage reach and affected-stage per-run figures include every run in stage `{stage}`."
                )),
                None => notes.push(format!(
                    "Run-level predicate (`{label}`): launch-time predicate qualification is tracked separately in sample health (independent of arm); stage reach and affected-stage per-run figures include every run in stage `{stage}`."
                )),
            }
        } else if let Some(since) = qualification_recorded_since {
            notes.push(format!(
                "Launch-time eligibility in sample health is recorded per run since {since} (qualification not recorded before {since}); stage reach and affected-stage per-run figures include every run in stage `{stage}`."
            ));
        }
        notes.push(
            "Affected-stage per-run figures cover all matching runs across qualifying families (open and merged); unmeasured runs are counted but excluded from mean and median tokens per run. Estimated cost per run uses the same pricing table and skips unpriced runs rather than treating them as zero."
                .into(),
        );
        if stage == "post_merge_review" {
            notes.push("The primary stage runs after the merge, so none of its tokens are in the per-merged-family figures here (the read stops at each family's merge). Measure per-merged-family post-merge totals with `boss cost rows --group-by pipeline_stage` over the same window.".into());
        }
    }
    if windowed {
        notes.push("Window bounds filter families by their first launch (`opened_at`) on the half-open interval [since, until); each matched family is counted whole up to its merge.".into());
    }
    notes.extend([
        "Per-driver rows group families by the driver of the family's first launched execution; later executions in the family may have run on another driver.".into(),
        "First-attempt CI is the first terminal CI result on the first head published after the family's first launch. Unobserved families are left out of the rate, with the denominator shown. CI-fix loops count launched CI-fix revisions and `ci_remediation` executions per family, merged or not.".into(),
        "Revisions per family, review batches and review findings are over every family, merged or not. Revisions per merged PR, post-merge follow-ups and median time to merge (first launch to merge) are over merged families only. Median time to ready (first launch to the first poll that saw the family ready for review: green CI on a head the family published, root in review, no open revision, no block, mergeable PR) is over every family that reached it, merged or not; the review-ready flag is derived on read and never stored, so the ledger re-evaluates it at each PR poll.".into(),
        format!(
            "Estimated cost per merged family is an API-equivalent list-price estimate from the engine pricing table (as of {}), not billing. Each run is priced from its model and four token classes (input, output, cache creation, cache read). A run whose model has no table entry, or that recorded no single model version, is unpriced, never $0; a family with any unpriced run is left out of the cost mean. Kiro is billed in provider credits, which are never converted to dollars: its runs and the families that used it are counted as credit-billed, are in no dollar or token mean, and are outside the unpriced share. Runs that ended before an agent launched called no model and are counted as never launched. The whole-family cost delta is withheld when either arm's unpriced share of measured runs or unpriced share of token-billed merged families exceeds {:.0}%; affected-stage per-run cost deltas are gated independently on that stage's own priced/unpriced runs.",
            boss_cost_pricing::PRICING_TABLE_AS_OF,
            cost::MAX_UNPRICED_SHARE_FOR_COST_DELTA * 100.0,
        ),
        "Tokens, output tokens, input tokens, cache-creation tokens and cache-read tokens per merged family average only merged families whose every run, up to the merge, recorded that figure, with excluded counts reported; a cache-creation count the family's drivers do not provide is reported apart from one that should have been recorded; missing classes and unmeasured runs are never priced as zero. The median and the trimmed mean (highest and lowest 10% of families dropped, rounded down) are over the same families; one runaway family moves the mean but not them. Per-stage means count a family that ran nothing in a stage as zero, so they add up to the mean. Post-merge reviews run after the merge and are not in these figures: read them with `boss cost rows`.".into(),
        "Estimated % of weekly quota per merged family is fitted from the stored quota-weight calibration (boss cost quota-weights), not a provider figure. Tokens are grouped by the driver of each run. Each weekly allowance of a driver is its own pool and is never added to another; agy and agy-3p are separate. Kiro is credits over the plan allowance, never tokens.".into(),
    ]);
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_storage_values::CostRunRecord;

    mod compact_build;

    fn run(tokens: Option<i64>) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id("run")
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .model("model")
            .maybe_input_tokens(tokens)
            .build()
    }

    /// A merged family that recorded `arms` at its launches, with one run.
    fn family(arms: &[RecordedLaunchArm]) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root("root")
            .launch_arms(arms.to_vec())
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(vec![run(Some(100))])
            .build()
    }

    #[test]
    fn unpublished_and_deleted_families_are_diagnosed_without_entering_arms() {
        let mut unpublished = family(&[arm_val(TREATMENT)]);
        unpublished.exclusion = Some("no_pr".into());
        unpublished.first_driver = Some("claude".into());
        let mut deleted = family(&[arm_val(CONTROL)]);
        deleted.exclusion = Some("deleted".into());
        deleted.first_driver = Some("claude".into());
        let report = build_experiment_outcomes(Some("alpha"), &[unpublished, deleted]);
        assert!(report.arms.iter().all(|arm| arm.outcomes.families == 0));
        assert!(!report.comparable);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("no_pr, arm=treatment, first_driver=claude: 1"))
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("deleted, arm=control, first_driver=claude: 1"))
        );
    }

    fn arm_val(name: &str) -> RecordedLaunchArm {
        RecordedLaunchArm::Arm(name.to_owned())
    }

    fn arm<'a>(outcomes: &'a ExperimentOutcomes, name: &str) -> &'a ArmOutcomes {
        outcomes.arms.iter().find(|arm| arm.arm == name).unwrap()
    }

    #[test]
    fn retired_prompt_placement_retries_leave_the_old_comparison() {
        use boss_feature_flags::{ExperimentArm, ExperimentArmSet, FeatureFlagsStore, TERSE_WORKER_OUTPUT_EXPERIMENT};
        let tmp = tempfile::TempDir::new().unwrap();
        let flags = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
        flags.load().unwrap();
        let completed: ExperimentArmSet = [(TERSE_WORKER_OUTPUT_EXPERIMENT, ExperimentArm::Treatment)]
            .into_iter()
            .collect();
        let mut retry = completed.clone();
        flags.stop_experiments_not_running(&mut retry);
        let outcomes = build_experiment_outcomes(
            Some(TERSE_WORKER_OUTPUT_EXPERIMENT),
            &[
                family(&[arm_val(completed.get(TERSE_WORKER_OUTPUT_EXPERIMENT).unwrap().as_str())]),
                family(&[arm_val(retry.get(TERSE_WORKER_OUTPUT_EXPERIMENT).unwrap().as_str())]),
            ],
        );
        assert_eq!(outcomes.stopped_families, 1);
        assert_eq!(arm(&outcomes, "treatment").outcomes.families, 1);
        assert_eq!(arm(&outcomes, "control").outcomes.families, 0);
    }

    #[test]
    fn a_family_enrols_in_the_arm_every_launch_recorded() {
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[
                family(&[arm_val("treatment")]),
                family(&[arm_val("treatment"), arm_val("treatment"), arm_val("treatment")]),
                family(&[arm_val("control"), arm_val("control")]),
            ],
        );
        assert_eq!(outcomes.experiment.as_deref(), Some("alpha"));
        assert_eq!(arm(&outcomes, "treatment").outcomes.families, 2);
        assert_eq!(arm(&outcomes, "control").outcomes.families, 1);
        assert_eq!(
            (
                outcomes.mixed_families,
                outcomes.stopped_families,
                outcomes.not_enrolled_families,
                outcomes.not_recorded_families,
            ),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn both_arms_are_present_and_empty_reads_as_zero_not_missing() {
        let outcomes = build_experiment_outcomes(Some("alpha"), &[]);
        let names: Vec<_> = outcomes.arms.iter().map(|arm| arm.arm.as_str()).collect();
        assert_eq!(names, ["treatment", "control"]);
        let treatment = &arm(&outcomes, "treatment").outcomes;
        assert_eq!(treatment.families, 0);
        assert_eq!(treatment.merge_rate, None);
        assert_eq!(treatment.first_attempt_ci_pass_rate, None);
        assert_eq!(treatment.ci_fix_loops_per_family, None);
        assert_eq!(treatment.median_ci_fix_loops_per_family, None);
        assert_eq!(treatment.median_time_to_merge_secs, None);
        assert_eq!(treatment.revisions_per_family, None);
        assert_eq!(treatment.revisions_per_merged_pr, None);
        assert_eq!(treatment.tokens_per_merged_family, None);
        assert!(arm(&outcomes, "treatment").by_driver.is_empty());
        assert!(!outcomes.comparable);
        assert_eq!(outcomes.min_comparable_families, MIN_COMPARABLE_FAMILIES_PER_ARM);
        assert_eq!(
            outcomes.not_comparable_reason.as_deref(),
            Some("treatment has 0 families and control has 0 families; need 15 per arm")
        );
        assert!(outcomes.deltas.is_none());
    }

    #[test]
    fn not_enrolled_and_not_recorded_families_are_counted_distinctly() {
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[
                // Every launch recorded a valid arm set without the experiment.
                family(&[RecordedLaunchArm::NotEnrolled]),
                family(&[RecordedLaunchArm::NotEnrolled, RecordedLaunchArm::NotEnrolled]),
                // Missing/unreadable launch data (or mixed not_enrolled + not_recorded, or no launches).
                family(&[RecordedLaunchArm::NotRecorded]),
                family(&[RecordedLaunchArm::NotEnrolled, RecordedLaunchArm::NotRecorded]),
                family(&[]),
            ],
        );
        assert_eq!(arm(&outcomes, "treatment").outcomes.families, 0);
        assert_eq!(arm(&outcomes, "control").outcomes.families, 0);
        assert_eq!(
            (
                outcomes.mixed_families,
                outcomes.stopped_families,
                outcomes.not_enrolled_families,
                outcomes.not_recorded_families,
            ),
            (0, 0, 2, 3)
        );
    }

    #[test]
    fn a_family_whose_launches_disagree_is_mixed_and_counted_not_compared() {
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[
                // The other arm at a later launch.
                family(&[arm_val("treatment"), arm_val("control")]),
                // A launch that recorded nothing for the experiment, before and after.
                family(&[RecordedLaunchArm::NotEnrolled, arm_val("treatment")]),
                family(&[arm_val("control"), RecordedLaunchArm::NotRecorded]),
                // An arm this build cannot compare.
                family(&[arm_val("holdout")]),
                family(&[arm_val("control")]),
            ],
        );
        assert_eq!(outcomes.mixed_families, 4);
        assert_eq!(outcomes.not_enrolled_families, 0);
        assert_eq!(outcomes.not_recorded_families, 0);
        assert_eq!(arm(&outcomes, "treatment").outcomes.families, 0);
        assert_eq!(arm(&outcomes, "control").outcomes.families, 1);
    }

    #[test]
    fn any_stopped_execution_leaves_the_family_out_whichever_arm_it_held() {
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[
                family(&[arm_val("treatment"), arm_val("stopped")]),
                family(&[arm_val("stopped")]),
                family(&[arm_val("control"), arm_val("stopped"), arm_val("control")]),
                family(&[arm_val("treatment")]),
            ],
        );
        assert_eq!(outcomes.stopped_families, 3);
        assert_eq!(outcomes.mixed_families, 0);
        assert_eq!(arm(&outcomes, "treatment").outcomes.families, 1);
        assert_eq!(arm(&outcomes, "control").outcomes.families, 0);
    }

    #[test]
    fn without_an_experiment_every_family_is_in_one_arm_and_none_is_excluded() {
        let outcomes = build_experiment_outcomes(
            None,
            &[
                family(&[]),
                family(&[arm_val("treatment"), arm_val("control")]),
                family(&[arm_val("stopped")]),
            ],
        );
        assert_eq!(outcomes.experiment, None);
        assert_eq!(outcomes.arms.len(), 1);
        assert_eq!(outcomes.arms[0].arm, ALL_FAMILIES_ARM);
        assert_eq!(outcomes.arms[0].outcomes.families, 3);
        assert_eq!(
            (
                outcomes.mixed_families,
                outcomes.stopped_families,
                outcomes.not_enrolled_families,
                outcomes.not_recorded_families,
            ),
            (0, 0, 0, 0)
        );
        assert!(!outcomes.comparable);
        assert_eq!(outcomes.not_comparable_reason, None);
        assert!(outcomes.deltas.is_none());
    }

    #[test]
    fn families_split_by_the_driver_of_their_first_launch() {
        let on = |driver: Option<&str>, tokens| {
            let mut record = family(&[arm_val("treatment")]);
            record.first_driver = driver.map(str::to_owned);
            record.runs = vec![run(Some(tokens))];
            record
        };
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[
                on(Some("claude"), 100),
                on(Some("claude"), 300),
                on(Some("codex"), 50),
                on(None, 7),
            ],
        );
        let treatment = arm(&outcomes, "treatment");
        assert_eq!(treatment.outcomes.families, 4);
        let drivers: Vec<_> = treatment
            .by_driver
            .iter()
            .map(|row| {
                (
                    row.driver.as_str(),
                    row.outcomes.families,
                    row.outcomes.tokens_per_merged_family,
                )
            })
            .collect();
        assert_eq!(
            drivers,
            [
                ("claude", 2, Some(200.0)),
                ("codex", 1, Some(50.0)),
                (UNKNOWN_DRIVER, 1, Some(7.0)),
            ]
        );
        // The arm figure is over every family, whatever its driver.
        assert_eq!(treatment.outcomes.tokens_per_merged_family, Some(114.25));
    }

    #[test]
    fn per_driver_deltas_apply_the_comparability_gate_to_each_cohort() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let on = |arm: &str, driver: &str, merged: bool| {
            let mut record = family(&[arm_val(arm)]);
            record.first_driver = Some(driver.to_owned());
            record.merged = merged;
            record
        };
        let mut records = Vec::new();
        for i in 0..min {
            records.push(on("treatment", "claude", i < 12));
            records.push(on("control", "claude", i < 9));
        }
        // codex is far below the gate in treatment and absent from control.
        records.push(on("treatment", "codex", true));
        let outcomes = build_experiment_outcomes(Some("alpha"), &records);
        // The overall comparison is gated on all families; codex's thinness
        // must not borrow that comparability.
        assert!(outcomes.comparable);
        let drivers: Vec<_> = outcomes.by_driver.iter().map(|row| row.driver.as_str()).collect();
        assert_eq!(drivers, ["claude", "codex"]);
        let claude = &outcomes.by_driver[0];
        assert!(claude.comparable);
        assert_eq!(claude.not_comparable_reason, None);
        let merge_delta = claude
            .deltas
            .as_ref()
            .and_then(|d| d.merge_rate)
            .expect("claude merge delta");
        assert!((merge_delta - 0.2).abs() < 1e-9, "got {merge_delta}");
        let codex = &outcomes.by_driver[1];
        assert!(!codex.comparable);
        assert_eq!(
            codex.not_comparable_reason.as_deref(),
            Some("treatment has 1 family and control has 0 families; need 15 per arm")
        );
        assert!(codex.deltas.is_none());
        // No experiment, no per-driver comparison.
        assert!(build_experiment_outcomes(None, &records).by_driver.is_empty());
    }

    #[test]
    fn rates_divide_by_their_own_denominators() {
        let mut open = family(&[arm_val("treatment")]);
        open.merged = false;
        open.runs = vec![];
        open.review_batches = 3;
        open.findings = 4;
        open.accepted_reviews = 3;
        open.first_ci = Some(false);
        open.ci_fix_loops = 4;
        open.revisions = 9; // counted in all-families revisions, not merged-only revisions
        let mut merged = family(&[arm_val("treatment")]);
        merged.revisions = 2;
        merged.ci_fix_loops = 1;
        merged.review_batches = 1;
        merged.findings = 2;
        merged.accepted_reviews = 2;
        merged.followups = 3;
        merged.first_ci = Some(true);
        merged.opened_at_epoch_s = Some(100);
        merged.merged_at_epoch_s = Some(700);
        let mut unobserved = family(&[arm_val("treatment")]);
        unobserved.followups = 1;
        unobserved.ci_fix_loops = 0;
        unobserved.opened_at_epoch_s = Some(200);
        unobserved.merged_at_epoch_s = Some(500);
        let outcomes = build_experiment_outcomes(Some("alpha"), &[open, merged, unobserved]);
        let treatment = &arm(&outcomes, "treatment").outcomes;
        assert_eq!(treatment.families, 3);
        assert_eq!(treatment.merged_families, 2);
        assert_eq!(treatment.merge_rate, Some(2.0 / 3.0));
        // CI: two observed, one pass; the unobserved family is not in the rate.
        assert_eq!(
            (treatment.ci_observed_families, treatment.first_attempt_ci_passes),
            (2, 1)
        );
        assert_eq!(treatment.first_attempt_ci_pass_rate, Some(0.5));
        // CI-fix loops: over every family (open + merged): [4, 1, 0] -> sum 5, mean 5/3, median 1.0.
        assert_eq!(treatment.ci_fix_loops, 5);
        assert_eq!(treatment.ci_fix_loops_per_family, Some(5.0 / 3.0));
        assert_eq!(treatment.median_ci_fix_loops_per_family, Some(1.0));
        // Median time to merge: over merged families with valid durations [600, 300] -> 450.0.
        assert_eq!(treatment.median_time_to_merge_secs, Some(450.0));
        // All-families revisions vs merged-only revisions stay distinct.
        assert_eq!(treatment.revisions, 11);
        assert_eq!(treatment.revisions_per_family, Some(11.0 / 3.0));
        assert_eq!(treatment.revisions_before_merge, 2);
        assert_eq!(treatment.revisions_per_merged_pr, Some(1.0));
        assert_eq!(treatment.post_merge_followups, 4);
        assert_eq!(treatment.post_merge_followups_per_merged_pr, Some(2.0));
        // Batches and findings: over every family, merged or not.
        assert_eq!(treatment.review_batches_per_pr, Some(4.0 / 3.0));
        assert_eq!(treatment.review_findings_per_pr, Some(2.0));
        assert_eq!(treatment.review_findings_per_review, Some(6.0 / 5.0));
    }

    #[test]
    fn median_time_to_ready_covers_open_families_and_skips_missing_or_negative_durations() {
        let timed = |opened: Option<i64>, green: Option<i64>, merged: bool| {
            let mut record = family(&[arm_val("treatment")]);
            record.opened_at_epoch_s = opened;
            record.first_green_at_epoch_s = green;
            record.merged = merged;
            record
        };
        // Valid: 600 (merged), 120 (open), 0 (open) -> median 120. Negative skew
        // and families with no green CI or no start are left out.
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[
                timed(Some(100), Some(700), true),
                timed(Some(100), Some(220), false),
                timed(Some(100), Some(100), false),
                timed(Some(500), Some(100), true),
                timed(Some(100), None, true),
                timed(None, Some(500), true),
            ],
        );
        assert_eq!(
            arm(&outcomes, "treatment").outcomes.median_time_to_ready_secs,
            Some(120.0)
        );
        let outcomes = build_experiment_outcomes(Some("alpha"), &[timed(Some(1), None, true)]);
        assert_eq!(arm(&outcomes, "treatment").outcomes.median_time_to_ready_secs, None);
    }

    #[test]
    fn median_time_to_merge_handles_odd_even_zero_and_skips_missing_or_negative_durations() {
        let timed = |opened: Option<i64>, merged_at: Option<i64>, merged: bool| {
            let mut record = family(&[arm_val("treatment")]);
            record.opened_at_epoch_s = opened;
            record.merged_at_epoch_s = merged_at;
            record.merged = merged;
            record
        };
        // Odd count (3 valid): 0, 120, 600 -> median 120.0. Open and negative-skew are excluded.
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[
                timed(Some(100), Some(100), true),  // 0s (valid)
                timed(Some(100), Some(700), true),  // 600s
                timed(Some(100), Some(220), true),  // 120s
                timed(Some(500), Some(100), true),  // negative skew (ignored)
                timed(None, Some(500), true),       // missing opened_at (ignored)
                timed(Some(100), Some(900), false), // open (ignored)
            ],
        );
        assert_eq!(
            arm(&outcomes, "treatment").outcomes.median_time_to_merge_secs,
            Some(120.0)
        );

        // Even count (2 valid): 100, 300 -> median 200.0.
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[timed(Some(10), Some(110), true), timed(Some(10), Some(310), true)],
        );
        assert_eq!(
            arm(&outcomes, "treatment").outcomes.median_time_to_merge_secs,
            Some(200.0)
        );

        // No valid durations -> None.
        let outcomes = build_experiment_outcomes(Some("alpha"), &[timed(Some(500), Some(100), true)]);
        assert_eq!(arm(&outcomes, "treatment").outcomes.median_time_to_merge_secs, None);
    }

    #[test]
    fn ci_fix_loops_median_handles_even_count() {
        let with_loops = |loops: u64| {
            let mut record = family(&[arm_val("control")]);
            record.ci_fix_loops = loops;
            record
        };
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[with_loops(0), with_loops(1), with_loops(4), with_loops(9)],
        );
        let control = &arm(&outcomes, "control").outcomes;
        assert_eq!(control.ci_fix_loops, 14);
        assert_eq!(control.ci_fix_loops_per_family, Some(3.5));
        assert_eq!(control.median_ci_fix_loops_per_family, Some(2.5));
    }

    #[test]
    fn not_comparable_reasons_name_the_short_arm_and_omit_deltas() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        // Only treatment short (2 vs 15).
        let mut records: Vec<_> = (0..2).map(|_| family(&[arm_val("treatment")])).collect();
        records.extend((0..min).map(|_| family(&[arm_val("control")])));
        let outcomes = build_experiment_outcomes(Some("alpha"), &records);
        assert!(!outcomes.comparable);
        assert_eq!(
            outcomes.not_comparable_reason.as_deref(),
            Some(format!("treatment has 2 families; need {min}").as_str())
        );
        assert!(outcomes.deltas.is_none());

        // Only control short (15 vs 1).
        let mut records: Vec<_> = (0..min).map(|_| family(&[arm_val("treatment")])).collect();
        records.push(family(&[arm_val("control")]));
        let outcomes = build_experiment_outcomes(Some("alpha"), &records);
        assert!(!outcomes.comparable);
        assert_eq!(
            outcomes.not_comparable_reason.as_deref(),
            Some(format!("control has 1 family; need {min}").as_str())
        );
        assert!(outcomes.deltas.is_none());

        // Both short (14 vs 14, just below threshold).
        let mut records: Vec<_> = (0..min - 1).map(|_| family(&[arm_val("treatment")])).collect();
        records.extend((0..min - 1).map(|_| family(&[arm_val("control")])));
        let outcomes = build_experiment_outcomes(Some("alpha"), &records);
        assert!(!outcomes.comparable);
        assert_eq!(
            outcomes.not_comparable_reason.as_deref(),
            Some(
                format!(
                    "treatment has {} families and control has {} families; need {min} per arm",
                    min - 1,
                    min - 1
                )
                .as_str()
            )
        );
        assert!(outcomes.deltas.is_none());
    }

    #[test]
    fn comparable_experiment_emits_treatment_minus_control_deltas_for_every_metric() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let mut records = Vec::new();
        for i in 0..min {
            let mut treated = family(&[arm_val("treatment")]);
            treated.merged = i < 12; // 12/15 = 0.8
            treated.opened_at_epoch_s = Some(1_000);
            treated.merged_at_epoch_s = treated.merged.then_some(1_600); // 600s
            treated.first_ci = Some(i < 9); // 9/15 = 0.6
            treated.ci_fix_loops = 1; // mean 1.0, median 1.0
            treated.revisions = if treated.merged { 1 } else { 4 }; // merged: 12/12 = 1.0; all: 24/15 = 1.6
            treated.review_batches = 2; // 2.0/PR
            treated.findings = 3; // 3.0/PR
            treated.followups = 1; // 1.0/merged PR
            treated.runs = if treated.merged { vec![run(Some(500))] } else { vec![] }; // 500 tokens/merged
            records.push(treated);

            let mut control = family(&[arm_val("control")]);
            control.merged = i < 9; // 9/15 = 0.6
            control.opened_at_epoch_s = Some(1_000);
            control.merged_at_epoch_s = control.merged.then_some(2_000); // 1000s
            control.first_ci = Some(i < 6); // 6/15 = 0.4
            control.ci_fix_loops = 3; // mean 3.0, median 3.0
            control.revisions = 2; // merged: 2.0; all: 2.0
            control.review_batches = 3; // 3.0/PR
            control.findings = 5; // 5.0/PR
            control.followups = 2; // 2.0/merged PR
            control.runs = if control.merged { vec![run(Some(800))] } else { vec![] }; // 800 tokens/merged
            records.push(control);
        }

        let outcomes = build_experiment_outcomes_in_window(Some("alpha"), None, &records, Some(100), Some(5_000));
        assert!(outcomes.comparable);
        assert_eq!(outcomes.not_comparable_reason, None);
        assert_eq!(outcomes.since_epoch_s, Some(100));
        assert_eq!(outcomes.until_epoch_s, Some(5_000));
        let deltas = outcomes.deltas.expect("deltas emitted when comparable");
        let approx = |actual: Option<f64>, expected: f64| {
            let value = actual.expect("expected Some delta");
            assert!((value - expected).abs() < 1e-9, "expected {expected}, got {value}");
        };
        approx(deltas.merge_rate, 0.2);
        approx(deltas.first_attempt_ci_pass_rate, 0.2);
        approx(deltas.ci_fix_loops_per_family, -2.0);
        approx(deltas.median_ci_fix_loops_per_family, -2.0);
        approx(deltas.median_time_to_merge_secs, -400.0);
        approx(deltas.revisions_per_family, -0.4);
        approx(deltas.revisions_per_merged_pr, -1.0);
        approx(deltas.review_batches_per_pr, -1.0);
        approx(deltas.review_findings_per_pr, -2.0);
        approx(deltas.post_merge_followups_per_merged_pr, -1.0);
        approx(deltas.tokens_per_merged_family, -300.0);
        assert_eq!(deltas.tokens_per_ci_fix_run, None);
        assert_eq!(deltas.median_ci_fix_wall_secs, None);
        assert_eq!(deltas.next_ci_green_rate, None);
        assert_eq!(deltas.ci_fix_bandaid_rate, None);
    }

    #[test]
    fn ci_fix_run_metrics_fold_tokens_wall_and_next_ci_green() {
        let mut treated = family(&[arm_val("treatment")]);
        treated.ci_fix_run_tokens = vec![100, 300];
        treated.ci_fix_run_wall_ms = vec![4_000, 6_000];
        treated.ci_fix_succeeded = 1;
        treated.ci_fix_attempts = 2;
        treated.ci_fix_bandaid_detected = 1;
        treated.ci_fix_bandaid_measured = 2;
        let mut control = family(&[arm_val("control")]);
        control.ci_fix_run_tokens = vec![200];
        control.ci_fix_run_wall_ms = vec![10_000];
        control.ci_fix_succeeded = 0;
        control.ci_fix_attempts = 1;
        let treatment = metrics(&[&treated]);
        let control_m = metrics(&[&control]);
        assert_eq!(treatment.tokens_per_ci_fix_run, Some(200.0));
        assert_eq!(treatment.median_ci_fix_wall_secs, Some(5.0));
        assert_eq!(treatment.next_ci_green_rate, Some(0.5));
        assert_eq!(treatment.ci_fix_bandaid_rate, Some(0.5));
        assert_eq!(control_m.tokens_per_ci_fix_run, Some(200.0));
        assert_eq!(control_m.median_ci_fix_wall_secs, Some(10.0));
        assert_eq!(control_m.next_ci_green_rate, Some(0.0));
        let deltas = compute_deltas(&treatment, &control_m, Some("ci_fix_revision"));
        assert_eq!(deltas.tokens_per_ci_fix_run, Some(0.0));
        assert_eq!(deltas.median_ci_fix_wall_secs, Some(-5.0));
        assert_eq!(deltas.next_ci_green_rate, Some(0.5));
        assert_eq!(deltas.ci_fix_bandaid_rate, None);
    }

    #[test]
    fn fallback_families_remain_in_intent_to_treat_metrics() {
        let mut fallback = family(&[arm_val("treatment")]);
        fallback.ci_fix_fallbacks = 1;
        fallback.ci_fix_run_tokens = vec![900];
        fallback.ci_fix_attempts = 1;
        fallback.ci_fix_succeeded = 1;
        fallback.ci_fix_loops = 2;
        fallback.ci_fix_run_wall_ms = vec![4000];
        fallback.ci_fix_bandaid_detected = 1;
        fallback.ci_fix_bandaid_measured = 2;
        let mut control = fallback.clone();
        control.launch_arms = family(&[arm_val("control")]).launch_arms;
        control.ci_fix_fallbacks = 0;
        let result = metrics(&[&fallback]);
        let comparison = metrics(&[&control]);
        assert_eq!(result.next_ci_green_rate, comparison.next_ci_green_rate);
        assert_eq!(result.tokens_per_ci_fix_run, comparison.tokens_per_ci_fix_run);
        assert_eq!(result.median_ci_fix_wall_secs, comparison.median_ci_fix_wall_secs);
        assert_eq!(result.ci_fix_loops_per_family, comparison.ci_fix_loops_per_family);
        assert_eq!(result.ci_fix_bandaid_rate, comparison.ci_fix_bandaid_rate);
        assert_eq!(result.ci_fix_fallbacks, 1);
        assert_eq!(result.ci_fix_attempts, 1);
        assert_eq!(result.next_ci_green_rate, Some(1.0));
        assert_eq!(result.tokens_per_ci_fix_run, Some(900.0));
    }

    #[test]
    fn comparable_delta_is_none_for_individual_metrics_missing_a_denominator() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let mut records = Vec::new();
        for _ in 0..min {
            let mut treated = family(&[arm_val("treatment")]);
            treated.merged = false; // no merged families in treatment
            treated.runs = vec![];
            records.push(treated);
            records.push(family(&[arm_val("control")]));
        }
        let outcomes = build_experiment_outcomes(Some("alpha"), &records);
        assert!(outcomes.comparable);
        let deltas = outcomes.deltas.expect("deltas struct emitted when comparable");
        assert_eq!(deltas.merge_rate, Some(-1.0));
        assert_eq!(deltas.first_attempt_ci_pass_rate, None);
        assert_eq!(deltas.revisions_per_merged_pr, None);
        assert_eq!(deltas.median_time_to_merge_secs, None);
        assert_eq!(deltas.tokens_per_merged_family, None);
        assert_eq!(deltas.revisions_per_family, Some(0.0));
    }

    #[test]
    fn an_unmeasured_family_is_counted_and_does_not_hide_the_measured_ones() {
        let with_tokens = |tokens: Option<i64>| {
            let mut record = family(&[arm_val("control")]);
            record.runs = vec![run(Some(100)), run(tokens)];
            record
        };
        let outcomes = build_experiment_outcomes(
            Some("alpha"),
            &[with_tokens(Some(100)), with_tokens(Some(300)), with_tokens(None)],
        );
        let control = &arm(&outcomes, "control").outcomes;
        assert_eq!(control.merged_families, 3);
        assert_eq!(control.tokens_per_merged_family, Some(300.0));
        assert_eq!(control.merged_families_tokens_unmeasured, 1);
        assert_eq!(control.merged_cost.runs_unmeasured, 1);
    }

    #[test]
    fn a_merged_family_with_no_recorded_run_is_unmeasured_not_zero_tokens() {
        let mut record = family(&[arm_val("control")]);
        record.runs = vec![];
        let outcomes = build_experiment_outcomes(Some("alpha"), &[record]);
        let control = &arm(&outcomes, "control").outcomes;
        assert_eq!(control.tokens_per_merged_family, None);
        assert_eq!(control.merged_families_tokens_unmeasured, 1);
    }

    #[test]
    fn an_open_family_costs_nothing_to_the_token_figure() {
        let mut open = family(&[arm_val("control")]);
        open.merged = false;
        open.runs = vec![run(None)];
        let outcomes = build_experiment_outcomes(Some("alpha"), &[open]);
        let control = &arm(&outcomes, "control").outcomes;
        assert_eq!(control.families, 1);
        assert_eq!(control.merged_families, 0);
        assert_eq!(control.merged_families_tokens_unmeasured, 0);
        assert_eq!(control.tokens_per_merged_family, None);
        assert_eq!(control.output_tokens_per_merged_family, None);
        assert_eq!(control.cache_read_tokens_per_merged_family, None);
    }

    #[test]
    fn output_and_cache_read_per_merged_family_average_measured_classes_and_emit_deltas() {
        let full_run = |input: i64, output: Option<i64>, cache_read: Option<i64>| {
            CostRunRecord::builder()
                .run_id("run")
                .execution_id("execution")
                .work_item_id("item")
                .execution_kind("task_implementation")
                .execution_status("completed")
                .run_status("completed")
                .created_at_epoch_s(1)
                .model("model")
                .input_tokens(input)
                .maybe_output_tokens(output)
                .maybe_cache_read_tokens(cache_read)
                .build()
        };

        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let mut records = Vec::new();
        for i in 0..min {
            let mut treated = family(&[arm_val("treatment")]);
            // One family lacks output_tokens on its second run; one lacks cache_read_tokens.
            // Neither may be coerced to zero.
            treated.runs = match i {
                0 => vec![full_run(100, Some(200), Some(1_000)), full_run(50, None, Some(2_000))],
                1 => vec![full_run(100, Some(300), None)],
                _ => vec![full_run(100, Some(300), Some(3_000))],
            };
            records.push(treated);

            let mut control = family(&[arm_val("control")]);
            control.runs = vec![full_run(100, Some(500), Some(5_000))];
            records.push(control);
        }

        let outcomes = build_experiment_outcomes(Some("terse_worker_output_instructions"), &records);
        assert!(outcomes.comparable);
        let treatment = &arm(&outcomes, "treatment").outcomes;
        assert_eq!(treatment.output_tokens_per_merged_family, Some(300.0));
        assert_eq!(treatment.merged_families_output_tokens_unmeasured, 1);
        assert_eq!(treatment.cache_read_tokens_per_merged_family, Some(3_000.0));
        assert_eq!(treatment.merged_families_cache_read_tokens_unmeasured, 1);

        let control = &arm(&outcomes, "control").outcomes;
        assert_eq!(control.output_tokens_per_merged_family, Some(500.0));
        assert_eq!(control.merged_families_output_tokens_unmeasured, 0);
        assert_eq!(control.cache_read_tokens_per_merged_family, Some(5_000.0));
        assert_eq!(control.merged_families_cache_read_tokens_unmeasured, 0);

        let deltas = outcomes.deltas.clone().expect("deltas emitted when comparable");
        assert_eq!(deltas.output_tokens_per_merged_family, Some(-200.0));
        assert_eq!(deltas.cache_read_tokens_per_merged_family, Some(-2_000.0));
        // Dummy `model` has no table entry: unpriced, never $0, cost delta withheld.
        assert!(treatment.unpriced_runs > 0);
        assert!(treatment.estimated_usd_per_merged_family.is_none());
        assert!(deltas.estimated_usd_per_merged_family.is_none());
        assert!(
            outcomes
                .estimated_usd_not_comparable_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("unpriced")),
            "{:?}",
            outcomes.estimated_usd_not_comparable_reason
        );
        assert_eq!(
            outcomes.pricing_table_as_of.as_deref(),
            Some(boss_cost_pricing::PRICING_TABLE_AS_OF)
        );
    }

    fn sonnet_run(input: i64, output: i64, cache_creation: i64, cache_read: i64) -> CostRunRecord {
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

    #[test]
    fn estimated_cost_delta_is_treatment_minus_control_from_the_pricing_table() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let mut records = Vec::new();
        for _ in 0..min {
            let mut treated = family(&[arm_val("treatment")]);
            treated.runs = vec![sonnet_run(1_000_000, 0, 0, 0)];
            records.push(treated);
            let mut control = family(&[arm_val("control")]);
            control.runs = vec![sonnet_run(0, 1_000_000, 0, 0)];
            records.push(control);
        }
        let outcomes = build_experiment_outcomes(Some("alpha"), &records);
        assert!(outcomes.comparable);
        assert!(outcomes.estimated_usd_not_comparable_reason.is_none());
        let treatment = &arm(&outcomes, "treatment").outcomes;
        assert_eq!(treatment.estimated_usd_per_merged_family, Some(2.0));
        assert_eq!(treatment.unpriced_runs, 0);
        assert_eq!(treatment.priced_runs, min as u64);
        let control = &arm(&outcomes, "control").outcomes;
        assert_eq!(control.estimated_usd_per_merged_family, Some(10.0));
        let deltas = outcomes.deltas.clone().expect("deltas emitted when comparable");
        assert_eq!(deltas.estimated_usd_per_merged_family, Some(-8.0));
        assert_eq!(
            outcomes.pricing_table_as_of.as_deref(),
            Some(boss_cost_pricing::PRICING_TABLE_AS_OF)
        );
    }

    /// A merged family whose runs are `(kind, stage, tokens)` triples, as the family
    /// outcome read stamps them with a pipeline stage.
    fn staged_family(arm: &str, runs: &[(&str, &str, i64)]) -> FamilyOutcomeRecord {
        let mut family = family(&[arm_val(arm)]);
        family.runs = runs
            .iter()
            .map(|(kind, stage, tokens)| {
                let mut run = run(Some(*tokens));
                run.execution_kind = (*kind).to_owned();
                run.pipeline_stage = Some((*stage).to_owned());
                run
            })
            .collect();
        family
    }

    fn arm_of(records: Vec<FamilyOutcomeRecord>, name: &str) -> FamilyOutcomeMetrics {
        arm(&build_experiment_outcomes(Some("alpha"), &records), name)
            .outcomes
            .clone()
    }

    #[test]
    fn median_and_trimmed_mean_ignore_one_runaway_family_the_mean_does_not() {
        // Nine ordinary families (1M tokens) and one 128M-token outlier.
        let mut records: Vec<_> = (0..9)
            .map(|_| staged_family("control", &[("task_implementation", "filed_work", 1_000_000)]))
            .collect();
        records.push(staged_family(
            "control",
            &[("task_implementation", "filed_work", 128_000_000)],
        ));
        let control = arm_of(records, "control");
        assert_eq!(control.tokens_per_merged_family, Some(13_700_000.0));
        assert_eq!(control.median_tokens_per_merged_family, Some(1_000_000.0));
        // One family off each end of ten: the outlier goes, the mean is ordinary.
        assert_eq!(control.trimmed_mean_tokens_per_merged_family, Some(1_000_000.0));
    }

    #[test]
    fn stage_tokens_partition_the_family_total_and_the_means_sum_to_the_family_mean() {
        let records = vec![
            staged_family(
                "control",
                &[
                    ("task_implementation", "filed_work", 600),
                    ("pr_review", "pre_merge_review", 300),
                    ("pr_review", "review_supervisor", 100),
                ],
            ),
            staged_family(
                "control",
                &[
                    ("task_implementation", "filed_work", 400),
                    ("revision_implementation", "ci_fix_revision", 200),
                ],
            ),
            // A stage this family never ran counts as zero in that stage's mean.
            staged_family("control", &[("task_implementation", "filed_work", 500)]),
        ];
        let control = arm_of(records, "control");
        let total = control.tokens_per_merged_family.unwrap();
        assert_eq!(total, (1_000.0 + 600.0 + 500.0) / 3.0);
        let by_stage: BTreeMap<_, _> = control
            .stage_tokens
            .iter()
            .map(|stage| (stage.stage.as_str(), stage))
            .collect();
        assert_eq!(
            control
                .stage_tokens
                .iter()
                .map(|stage| stage.stage.as_str())
                .collect::<Vec<_>>(),
            ["filed_work", "ci_fix_revision", "pre_merge_review", "review_supervisor"]
        );
        let summed: f64 = control
            .stage_tokens
            .iter()
            .map(|stage| stage.mean_tokens_per_merged_family.unwrap())
            .sum();
        assert!(
            (summed - total).abs() < 1e-9,
            "stage means {summed} vs family mean {total}"
        );
        assert_eq!(
            control.stage_tokens.iter().map(|stage| stage.total_tokens).sum::<u64>(),
            2_100
        );
        assert_eq!(by_stage["filed_work"].total_tokens, 1_500);
        assert_eq!(by_stage["filed_work"].median_tokens_per_merged_family, Some(500.0));
        // Two of three families ran no CI fix, so its median is zero.
        assert_eq!(by_stage["ci_fix_revision"].median_tokens_per_merged_family, Some(0.0));
    }

    #[test]
    fn a_run_without_a_resolved_stage_is_bucketed_by_its_execution_kind() {
        let mut one = family(&[arm_val("control")]);
        let mut review = run(Some(40));
        review.execution_kind = "pr_review".to_owned();
        one.runs = vec![run(Some(60)), review];
        let control = arm_of(vec![one], "control");
        let stages: Vec<_> = control
            .stage_tokens
            .iter()
            .map(|s| (s.stage.as_str(), s.total_tokens))
            .collect();
        // A review with no role is not a supervisor, so it is a plain pre-merge review.
        assert_eq!(stages, [("filed_work", 60), ("pre_merge_review", 40)]);
    }

    #[test]
    fn the_primary_stage_delta_leads_and_a_stage_one_arm_skipped_counts_as_zero() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let mut records = Vec::new();
        for _ in 0..min {
            // Treatment spends less in review and runs no supervisor.
            records.push(staged_family(
                "treatment",
                &[
                    ("task_implementation", "filed_work", 1_000),
                    ("pr_review", "pre_merge_review", 100),
                ],
            ));
            records.push(staged_family(
                "control",
                &[
                    ("task_implementation", "filed_work", 1_000),
                    ("pr_review", "pre_merge_review", 400),
                    ("pr_review", "review_supervisor", 50),
                ],
            ));
        }
        let outcomes =
            build_experiment_outcomes_in_window(Some("alpha"), Some("pre_merge_review"), &records, None, None);
        assert_eq!(outcomes.primary_stage.as_deref(), Some("pre_merge_review"));
        let deltas = outcomes.deltas.expect("comparable");
        let stages: Vec<_> = deltas
            .stage_tokens
            .iter()
            .map(|stage| {
                (
                    stage.stage.as_str(),
                    stage.mean_tokens_per_merged_family,
                    stage.median_tokens_per_merged_family,
                )
            })
            .collect();
        assert_eq!(
            stages,
            [
                ("pre_merge_review", Some(-300.0), Some(-300.0)),
                ("filed_work", Some(0.0), Some(0.0)),
                ("review_supervisor", Some(-50.0), Some(-50.0)),
            ]
        );
        // The per-stage deltas add up to the whole-family delta.
        let summed: f64 = deltas
            .stage_tokens
            .iter()
            .map(|stage| stage.mean_tokens_per_merged_family.unwrap())
            .sum();
        assert_eq!(Some(summed), deltas.tokens_per_merged_family);
        assert_eq!(deltas.median_tokens_per_merged_family, Some(-350.0));
        assert_eq!(deltas.trimmed_mean_tokens_per_merged_family, Some(-350.0));
        assert!(
            outcomes
                .notes
                .iter()
                .any(|note| note.contains("primary stage is `pre_merge_review`"))
        );
    }

    #[test]
    fn a_post_merge_primary_stage_says_why_it_has_no_tokens_here() {
        let outcomes = build_experiment_outcomes_in_window(Some("alpha"), Some("post_merge_review"), &[], None, None);
        assert!(
            outcomes.notes.iter().any(|note| note.contains("runs after the merge")),
            "{:?}",
            outcomes.notes
        );
    }

    #[test]
    fn driver_scoped_experiment_filters_historical_and_new_inapplicable_drivers_from_arms_and_gate() {
        let on = |driver: Option<&str>, launch_arm: RecordedLaunchArm, merged: bool, tokens: i64| {
            let mut record = family(&[launch_arm]);
            record.first_driver = driver.map(str::to_owned);
            record.merged = merged;
            record.runs = vec![run(Some(tokens))];
            record
        };
        let mut records = Vec::new();
        // Historical Claude-first families: 12 treatment vs 2 control (below 15-family gate).
        for _ in 0..12 {
            records.push(on(Some("claude"), arm_val("treatment"), true, 1_000));
        }
        for _ in 0..2 {
            records.push(on(Some("claude"), arm_val("control"), true, 1_000));
        }
        // Historical Grok-first families that drew arms before driver-scoped enrolment:
        // 2 treatment vs 6 control — enough to pollute headline figures if unfiltered.
        for _ in 0..2 {
            records.push(on(Some("grok"), arm_val("treatment"), true, 500));
        }
        for _ in 0..6 {
            records.push(on(Some("grok"), arm_val("control"), false, 5_000));
        }
        // New Grok-first launch recording `not_applicable`.
        records.push(on(Some("grok"), arm_val("not_applicable"), true, 500));
        // Unknown-driver historical family recording `treatment` is also not applicable.
        records.push(on(None, arm_val("treatment"), true, 500));
        // Pre-experiment Grok family (`not_enrolled`) stays `not_enrolled`, not `not_applicable`.
        records.push(on(Some("grok"), RecordedLaunchArm::NotEnrolled, true, 500));

        let outcomes = build_experiment_outcomes_for_drivers(
            Some("claude_lean_environment_v2"),
            None,
            &records,
            Some(&["claude"]),
            None,
            None,
        );
        assert_eq!(outcomes.applicable_drivers, vec!["claude"]);
        assert_eq!(arm(&outcomes, "treatment").outcomes.families, 12);
        assert_eq!(arm(&outcomes, "control").outcomes.families, 2);
        assert_eq!(outcomes.not_applicable_families, 10);
        assert_eq!(outcomes.not_enrolled_families, 1);
        assert_eq!(outcomes.mixed_families, 0);
        assert_eq!(outcomes.stopped_families, 0);
        assert!(!outcomes.comparable);
        assert_eq!(
            outcomes.not_comparable_reason.as_deref(),
            Some("treatment has 12 families and control has 2 families; need 15 per arm")
        );
        assert!(outcomes.deltas.is_none());
        let drivers: Vec<_> = outcomes.by_driver.iter().map(|d| d.driver.as_str()).collect();
        assert_eq!(drivers, ["claude"]);
    }

    #[test]
    fn multi_driver_scoped_experiment_compares_applicable_drivers_and_emits_per_driver_deltas() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let on = |driver: &str, arm_name: &str, merged: bool| {
            let mut record = family(&[arm_val(arm_name)]);
            record.first_driver = Some(driver.to_owned());
            record.merged = merged;
            record
        };
        let mut records = Vec::new();
        for i in 0..min {
            records.push(on("claude", "treatment", i < 12));
            records.push(on("claude", "control", i < 9));
        }
        // Codex has 2 per arm (applicable, included in headline, individually below gate).
        for _ in 0..2 {
            records.push(on("codex", "treatment", true));
            records.push(on("codex", "control", false));
        }
        // Grok is inapplicable and excluded from headline arms and by_driver.
        for _ in 0..10 {
            records.push(on("grok", "control", false));
        }

        let outcomes = build_experiment_outcomes_for_drivers(
            Some("blocking_waits"),
            None,
            &records,
            Some(&["claude", "codex"]),
            None,
            None,
        );
        assert_eq!(outcomes.applicable_drivers, vec!["claude", "codex"]);
        assert_eq!(arm(&outcomes, "treatment").outcomes.families, (min + 2) as u64);
        assert_eq!(arm(&outcomes, "control").outcomes.families, (min + 2) as u64);
        assert_eq!(outcomes.not_applicable_families, 10);
        assert!(outcomes.comparable);
        assert!(outcomes.deltas.is_some());

        let drivers: Vec<_> = outcomes.by_driver.iter().map(|d| d.driver.as_str()).collect();
        assert_eq!(drivers, ["claude", "codex"]);
        assert!(outcomes.by_driver[0].comparable);
        assert!(outcomes.by_driver[0].deltas.is_some());
        assert!(!outcomes.by_driver[1].comparable);
        assert!(outcomes.by_driver[1].deltas.is_none());
    }

    fn staged_run(id: &str, stage: &str, tokens: Option<i64>) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id(id)
            .execution_id(format!("exec-{id}"))
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(10)
            .model("model")
            .maybe_input_tokens(tokens)
            .pipeline_stage(stage)
            .build()
    }

    #[test]
    fn reached_stage_qualifies_both_arms_symmetrically_and_restricts_all_metrics() {
        let mut records = Vec::new();
        // Treatment: 2 qualifying (1 merged, 1 open) + 3 non-qualifying (all merged, huge tokens).
        let mut t_q_merged = family(&[arm_val("treatment")]);
        t_q_merged.first_driver = Some("claude".into());
        t_q_merged.opened_at_epoch_s = Some(100);
        t_q_merged.merged_at_epoch_s = Some(200);
        t_q_merged.revisions = 2;
        t_q_merged.findings = 4;
        t_q_merged.followups = 1;
        t_q_merged.runs = vec![
            staged_run("t-impl-1", "filed_work", Some(1_000)),
            staged_run("t-rev-1", "pre_merge_review", Some(200)),
            staged_run("t-rev-2", "pre_merge_review", Some(400)),
        ];
        records.push(t_q_merged);

        let mut t_q_open = family(&[arm_val("treatment")]);
        t_q_open.first_driver = Some("claude".into());
        t_q_open.merged = false;
        t_q_open.revisions = 0;
        t_q_open.findings = 2;
        t_q_open.runs = vec![
            staged_run("t-impl-2", "filed_work", Some(1_000)),
            staged_run("t-rev-3", "pre_merge_review", Some(600)),
        ];
        records.push(t_q_open);

        for i in 0..3 {
            let mut untouched = family(&[arm_val("treatment")]);
            untouched.first_driver = Some("codex".into());
            untouched.opened_at_epoch_s = Some(100);
            untouched.merged_at_epoch_s = Some(9_000);
            untouched.revisions = 9;
            untouched.findings = 9;
            untouched.followups = 9;
            untouched.runs = vec![staged_run(&format!("t-other-{i}"), "filed_work", Some(50_000))];
            records.push(untouched);
        }

        // Control: 1 qualifying (merged, with 1 measured and 1 unmeasured stage run) + 2 non-qualifying.
        let mut c_q_merged = family(&[arm_val("control")]);
        c_q_merged.first_driver = Some("claude".into());
        c_q_merged.opened_at_epoch_s = Some(100);
        c_q_merged.merged_at_epoch_s = Some(500);
        c_q_merged.revisions = 1;
        c_q_merged.findings = 1;
        c_q_merged.followups = 0;
        c_q_merged.runs = vec![
            staged_run("c-impl-1", "filed_work", Some(2_000)),
            staged_run("c-rev-1", "pre_merge_review", Some(1_000)),
            staged_run("c-rev-2", "pre_merge_review", None),
        ];
        records.push(c_q_merged);

        for i in 0..2 {
            let mut untouched = family(&[arm_val("control")]);
            untouched.first_driver = Some("claude".into());
            untouched.merged = false;
            untouched.runs = vec![staged_run(&format!("c-other-{i}"), "filed_work", Some(1_000))];
            records.push(untouched);
        }

        let restricted = build_experiment_outcomes_with_options(
            &records,
            &ExperimentOutcomesOptions {
                experiment: Some("delta_rereview"),
                primary_stage: Some("pre_merge_review"),
                reached_stage: true,
                ..Default::default()
            },
        );
        assert!(restricted.reached_stage);
        let t = &arm(&restricted, "treatment").outcomes;
        assert_eq!(t.families, 2, "only qualifying treatment families");
        assert_eq!(t.enrolled_families, Some(5));
        assert_eq!(t.qualifying_families, Some(2));
        assert_eq!(t.merged_families, 1);
        assert_eq!(t.merge_rate, Some(0.5));
        assert_eq!(t.median_time_to_merge_secs, Some(100.0));
        assert_eq!(t.revisions_per_family, Some(1.0));
        assert_eq!(t.review_findings_per_pr, Some(3.0));
        assert_eq!(t.post_merge_followups_per_merged_pr, Some(1.0));
        assert_eq!(t.tokens_per_merged_family, Some(1_600.0));

        // Affected-stage per-run figures over qualifying treatment families (open + merged):
        // runs: 200, 400, 600 -> 3 measured runs, mean 400, median 400, 1.5 runs/qualifying family.
        let t_runs = t.affected_stage_runs.as_ref().expect("stage run stats present");
        assert_eq!(t_runs.stage, "pre_merge_review");
        assert_eq!(t_runs.runs, 3);
        assert_eq!(t_runs.runs_measured, 3);
        assert_eq!(t_runs.runs_unmeasured, 0);
        assert_eq!(t_runs.mean_tokens_per_run, Some(400.0));
        assert_eq!(t_runs.median_tokens_per_run, Some(400.0));
        assert_eq!(t_runs.runs_per_qualifying_family, Some(1.5));

        let c = &arm(&restricted, "control").outcomes;
        assert_eq!(c.families, 1, "control qualifies symmetrically");
        assert_eq!(c.enrolled_families, Some(3));
        assert_eq!(c.qualifying_families, Some(1));
        assert_eq!(c.merge_rate, Some(1.0));
        let c_runs = c.affected_stage_runs.as_ref().expect("control stage run stats");
        assert_eq!(c_runs.runs, 2);
        assert_eq!(c_runs.runs_measured, 1);
        assert_eq!(c_runs.runs_unmeasured, 1);
        assert_eq!(
            c_runs.mean_tokens_per_run,
            Some(1_000.0),
            "unmeasured run not priced as zero"
        );
        assert_eq!(c_runs.median_tokens_per_run, Some(1_000.0));
        assert_eq!(c_runs.runs_per_qualifying_family, Some(2.0));

        // Per-driver rows also carry qualifying counts next to enrolled totals.
        let t_codex = arm(&restricted, "treatment")
            .by_driver
            .iter()
            .find(|d| d.driver == "codex")
            .unwrap();
        assert_eq!(t_codex.outcomes.families, 0);
        assert_eq!(t_codex.outcomes.enrolled_families, Some(3));
        assert_eq!(t_codex.outcomes.qualifying_families, Some(0));
    }

    #[test]
    fn reached_stage_applies_15_family_gate_to_qualifying_families_and_emits_stage_run_deltas() {
        let min = MIN_COMPARABLE_FAMILIES_PER_ARM as usize;
        let make = |arm_name: &str, idx: usize, reached: bool, stage_tokens: i64| {
            let mut rec = family(&[arm_val(arm_name)]);
            rec.first_driver = Some("claude".into());
            rec.runs = if reached {
                vec![
                    staged_run(&format!("{arm_name}-i-{idx}"), "filed_work", Some(1_000)),
                    staged_run(&format!("{arm_name}-s-{idx}"), "review_supervisor", Some(stage_tokens)),
                ]
            } else {
                vec![staged_run(&format!("{arm_name}-i-{idx}"), "filed_work", Some(1_000))]
            };
            rec
        };

        // 20 enrolled per arm, but only 14 qualifying in control -> NOT comparable when restricted.
        let mut short_records = Vec::new();
        for i in 0..20 {
            short_records.push(make("treatment", i, i < min, 300));
            short_records.push(make("control", i, i < min - 1, 900));
        }
        let all_mode = build_experiment_outcomes_with_options(
            &short_records,
            &ExperimentOutcomesOptions {
                experiment: Some("supervisor_standard_tier"),
                primary_stage: Some("review_supervisor"),
                reached_stage: false,
                ..Default::default()
            },
        );
        assert!(all_mode.comparable, "20 enrolled per arm passes all-families gate");
        assert_eq!(arm(&all_mode, "control").outcomes.enrolled_families, Some(20));
        assert_eq!(arm(&all_mode, "control").outcomes.qualifying_families, Some(14));

        let restricted_short = build_experiment_outcomes_with_options(
            &short_records,
            &ExperimentOutcomesOptions {
                experiment: Some("supervisor_standard_tier"),
                primary_stage: Some("review_supervisor"),
                reached_stage: true,
                ..Default::default()
            },
        );
        assert!(!restricted_short.comparable, "14 qualifying in control fails gate");
        assert_eq!(
            restricted_short.not_comparable_reason.as_deref(),
            Some("control has 14 qualifying families; need 15")
        );
        assert!(restricted_short.deltas.is_none());

        // Add one more qualifying control family -> now 15 vs 15, comparable with per-run deltas.
        short_records.push(make("control", 99, true, 900));
        let restricted_ok = build_experiment_outcomes_with_options(
            &short_records,
            &ExperimentOutcomesOptions {
                experiment: Some("supervisor_standard_tier"),
                primary_stage: Some("review_supervisor"),
                reached_stage: true,
                ..Default::default()
            },
        );
        assert!(restricted_ok.comparable);
        let deltas = restricted_ok.deltas.as_ref().expect("deltas emitted at 15 qualifying");
        let run_deltas = deltas.affected_stage_runs.as_ref().expect("stage run deltas");
        assert_eq!(run_deltas.mean_tokens_per_run, Some(-600.0));
        assert_eq!(run_deltas.median_tokens_per_run, Some(-600.0));
        assert_eq!(run_deltas.runs_per_qualifying_family, Some(0.0));
    }

    #[test]
    fn stage_reach_counts_all_stage_runs_while_health_tracks_run_predicate_qualification() {
        let mut records = Vec::new();
        // Treatment: 1 family with no-evidence CI-fix (matches predicate), 1 with evidence CI-fix (does NOT match).
        let mut t_match = family(&[arm_val("treatment")]);
        t_match.runs = vec![staged_run("t-no-ev", "ci_fix_revision", Some(250))];
        t_match
            .run_experiment_matches
            .insert("t-no-ev".into(), vec!["ci_fix_standard_tier".into()]);
        records.push(t_match);

        let mut t_evidence = family(&[arm_val("treatment")]);
        t_evidence.runs = vec![staged_run("t-ev", "ci_fix_revision", Some(900))];
        t_evidence.run_experiment_matches.insert("t-ev".into(), vec![]);
        records.push(t_evidence);

        // Control: 1 family with no-evidence CI-fix (matches predicate), 1 historical run with no match record.
        let mut c_match = family(&[arm_val("control")]);
        c_match.runs = vec![staged_run("c-no-ev", "ci_fix_revision", Some(750))];
        c_match
            .run_experiment_matches
            .insert("c-no-ev".into(), vec!["ci_fix_standard_tier".into()]);
        records.push(c_match);

        let mut c_historical = family(&[arm_val("control")]);
        c_historical.runs = vec![staged_run("c-old", "ci_fix_revision", Some(850))];
        records.push(c_historical.clone());

        let outcomes = build_experiment_outcomes_with_options(
            &records,
            &ExperimentOutcomesOptions {
                experiment: Some("ci_fix_standard_tier"),
                primary_stage: Some("ci_fix_revision"),
                run_predicate_label: Some("CI-fix revision with no failing check attached"),
                since_epoch_s: Some(0),
                until_epoch_s: Some(172_800),
                has_run_predicate: true,
                reached_stage: true,
                ..Default::default()
            },
        );
        assert_eq!(
            outcomes.run_predicate_label.as_deref(),
            Some("CI-fix revision with no failing check attached")
        );
        // Every family that ran `ci_fix_revision` counts as having reached it.
        let t = &arm(&outcomes, "treatment").outcomes;
        assert_eq!(t.families, 2);
        assert_eq!(t.enrolled_families, Some(2));
        assert_eq!(t.qualifying_families, Some(2));
        assert_eq!(t.affected_stage_runs.as_ref().unwrap().runs, 2);
        assert_eq!(t.affected_stage_runs.as_ref().unwrap().mean_tokens_per_run, Some(575.0));

        let c = &arm(&outcomes, "control").outcomes;
        assert_eq!(c.families, 2);
        assert_eq!(c.enrolled_families, Some(2));
        assert_eq!(c.qualifying_families, Some(2));
        assert_eq!(c.affected_stage_runs.as_ref().unwrap().runs, 2);
        assert_eq!(c.affected_stage_runs.as_ref().unwrap().mean_tokens_per_run, Some(800.0));

        // Narrow launch-predicate qualification remains distinct in sample health.
        let health = outcomes.health.unwrap();
        let treatment = &health.overall.arms[0];
        assert_eq!(treatment.qualifying_events, Some(1));
        assert_eq!(treatment.unknown_qualification_runs, 0);
        assert_eq!(treatment.qualification_recorded_since, None);
        assert_eq!(treatment.qualifying_events_per_day, Some(0.5));
        assert_eq!(treatment.comparison_projection.days_remaining, Some(13.0));
        assert_eq!(treatment.comparison_projection.projected_epoch_s, Some(1_296_000));
        let control = &health.overall.arms[1];
        assert_eq!(control.qualifying_events, Some(1));
        assert_eq!(control.unknown_qualification_runs, 1);
        assert_eq!(
            control.qualification_recorded_since.as_deref(),
            Some("2026-12-03T17:50:39Z")
        );
        assert_eq!(control.qualifying_events_per_day, Some(86_400.0 / 172_790.0));
        assert_eq!(control.comparison_projection.days_remaining, Some(13.0));

        // When only unmeasured historical runs exist, qualification is unknown (`None`), never `Some(0)`.
        let historical_only = build_experiment_outcomes_with_options(
            &[c_historical],
            &ExperimentOutcomesOptions {
                experiment: Some("ci_fix_standard_tier"),
                primary_stage: Some("ci_fix_revision"),
                run_predicate_label: Some("CI-fix revision with no failing check attached"),
                since_epoch_s: Some(0),
                until_epoch_s: Some(172_800),
                has_run_predicate: true,
                reached_stage: false,
                ..Default::default()
            },
        );
        assert_eq!(arm(&historical_only, "control").outcomes.qualifying_families, Some(1));
        let hist_control = &historical_only.health.unwrap().overall.arms[1];
        assert_eq!(hist_control.qualifying_events, None);
        assert_eq!(hist_control.unknown_qualification_runs, 1);
        assert_eq!(
            hist_control.qualification_recorded_since.as_deref(),
            Some("2026-12-03T17:50:39Z")
        );
    }

    #[test]
    fn health_counts_runs_in_window_but_forecasts_distinct_families_and_empty_drivers() {
        let mut record = family(&[arm_val("treatment")]);
        record.first_driver = Some("claude".into());
        record.runs = vec![
            staged_run("a", "ci_fix_revision", Some(10)),
            staged_run("b", "ci_fix_revision", None),
        ];
        let mut outside = staged_run("outside", "ci_fix_revision", Some(10));
        outside.created_at_epoch_s = 86_400;
        record.runs.push(outside);
        let report = build_experiment_outcomes_with_options(
            &[record],
            &ExperimentOutcomesOptions {
                experiment: Some("example"),
                primary_stage: Some("ci_fix_revision"),
                applicable_drivers: Some(&["claude", "codex"]),
                since_epoch_s: Some(0),
                until_epoch_s: Some(172_800),
                observed_at_epoch_s: Some(86_400),
                ..Default::default()
            },
        );
        let health = report.health.unwrap();
        let t = &health.overall.arms[0];
        assert_eq!(t.qualifying_events, Some(2));
        assert_eq!(t.qualifying_events_per_day, Some(2.0));
        assert_eq!(t.comparison_projection.days_remaining, Some(14.0));
        assert_eq!(health.by_driver[0].arms[0], *t);
        let empty = &health.by_driver[1];
        assert_eq!(empty.driver.as_deref(), Some("codex"));
        assert_eq!(empty.arms[0].qualifying_events, Some(0));
        assert_eq!(empty.arms[0].comparison_projection.days_remaining, None);
        assert_eq!(
            empty.arms[0].comparison_projection.not_projected_reason.as_deref(),
            Some("0 comparison families in window")
        );
    }

    #[test]
    fn health_warns_overall_and_per_driver_and_accounts_for_exclusions() {
        let mut families: Vec<_> = (0..40)
            .map(|i| {
                let mut f = family(&[arm_val(if i < 30 { "treatment" } else { "control" })]);
                f.first_driver = Some("claude".into());
                f
            })
            .collect();
        families.push(family(&[arm_val("treatment"), RecordedLaunchArm::NotEnrolled]));
        families.push(family(&[arm_val("treatment"), arm_val("control")]));
        let report = build_experiment_outcomes(Some("example"), &families);
        let health = report.health.unwrap();
        assert!(health.overall.sample_ratio.warning);
        assert_eq!(health.by_driver[0].sample_ratio, health.overall.sample_ratio);
        assert_eq!(health.overall.excluded.iter().map(|e| e.families).sum::<u64>(), 2);
        assert_eq!(health.overall.excluded[0].arm, "treatment");
        assert_eq!(health.overall.excluded[1].arm, "unassigned");
        assert_eq!(health.overall.arms[0].qualifying_events, None);
        assert_eq!(health.overall.arms[0].qualifying_events_per_day, None);
    }

    #[test]
    fn investigation_health_counts_launch_eligibility_not_every_filed_work_run() {
        let mut f = family(&[arm_val("treatment")]);
        f.runs = vec![
            staged_run("design", "filed_work", Some(1)),
            staged_run("implementation", "filed_work", Some(1)),
        ];
        f.run_investigation_routing_qualification.insert("design".into(), true);
        f.run_investigation_routing_qualification
            .insert("implementation".into(), false);
        let options = ExperimentOutcomesOptions {
            experiment: Some("investigation_routing"),
            primary_stage: Some("filed_work"),
            since_epoch_s: Some(0),
            until_epoch_s: Some(86_400),
            ..Default::default()
        };
        let report = build_experiment_outcomes_with_options(&[f.clone()], &options);
        assert_eq!(report.arms[0].outcomes.affected_stage_runs.as_ref().unwrap().runs, 2);
        let arm = report.health.unwrap().overall.arms.remove(0);
        assert_eq!(arm.qualifying_events, Some(1));
        assert_eq!(arm.qualifying_events_per_day, Some(1.0));
        f.run_investigation_routing_qualification.clear();
        let legacy = build_experiment_outcomes_with_options(&[f], &options).health.unwrap();
        assert_eq!(legacy.overall.arms[0].qualifying_events, None);
        assert_eq!(legacy.overall.arms[0].unknown_qualification_runs, 2);
        assert_eq!(
            legacy.overall.arms[0].qualification_recorded_since.as_deref(),
            Some("2026-12-04T05:53:40Z")
        );
        assert_eq!(legacy.overall.arms[0].qualifying_events_per_day, None);
        assert_eq!(legacy.overall.arms[0].comparison_projection.days_remaining, Some(14.0));
    }

    #[test]
    fn kiro_families_are_excluded_as_not_applicable_even_for_all_driver_experiments() {
        let mut claude_t = family(&[arm_val("treatment")]);
        claude_t.first_driver = Some("claude".into());
        claude_t.merged = true;
        claude_t.runs = vec![staged_run("r_c_t", "filed_work", Some(1_000))];

        let mut claude_c = family(&[arm_val("control")]);
        claude_c.first_driver = Some("claude".into());
        claude_c.merged = true;
        claude_c.runs = vec![staged_run("r_c_c", "filed_work", Some(2_000))];

        let mut kiro_t = family(&[arm_val("treatment")]);
        kiro_t.first_driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
        kiro_t.merged = true;
        let mut kiro_run = staged_run("r_k_t", "filed_work", None);
        kiro_run.driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
        kiro_t.runs = vec![kiro_run];

        // Even with `applicable_drivers: None` (ApplicableDrivers::All), Kiro
        // is left out on the existing `not_applicable` count and never enters
        // either arm or dilutes tokens per merged family.
        let report = build_experiment_outcomes(Some("any_token_experiment"), &[claude_t, claude_c, kiro_t.clone()]);
        assert_eq!(report.not_applicable_families, 1);
        assert_eq!(report.arms[0].outcomes.families, 1);
        assert_eq!(report.arms[1].outcomes.families, 1);
        assert_eq!(report.arms[0].outcomes.tokens_per_merged_family, Some(1_000.0));
        assert_eq!(report.arms[1].outcomes.tokens_per_merged_family, Some(2_000.0));
        assert!(
            report.arms[0]
                .by_driver
                .iter()
                .all(|driver| driver.driver != boss_protocol::DRIVER_SLUG_KIRO)
        );

        // And in the unexperimented all-families view, Kiro is never counted as
        // a 0-token merged family: it is credit-billed, not a token gap.
        let all = build_experiment_outcomes(None, &[kiro_t]);
        let outcomes = &all.arms[0].outcomes;
        assert_eq!(outcomes.tokens_per_merged_family, None);
        assert_eq!(outcomes.merged_families_credit_billed, 1);
        assert_eq!(outcomes.merged_families_tokens_credit_billed, 1);
        assert_eq!(outcomes.credit_billed_runs, 1);
        assert_eq!(outcomes.merged_families_tokens_unmeasured, 0);
        assert_eq!(outcomes.unpriced_runs, 0);
        assert!(
            all.notes
                .iter()
                .any(|note| note.contains("1 credit-billed runs (1 merged families)")),
            "left out of the priced share, so it is stated: {:?}",
            all.notes
        );
    }

    #[test]
    fn merged_family_with_kiro_and_measured_unpriced_run_stays_accounted_on_both_sides() {
        let mut mixed = family(&[]);
        mixed.first_driver = Some("claude".into());
        mixed.merged = true;
        let mut kiro_run = staged_run("r_kiro", "filed_work", None);
        kiro_run.driver = Some(boss_protocol::DRIVER_SLUG_KIRO.into());
        let mut unpriced_measured = priced_staged_run("pre_merge_review", "unknown-future-model", 100, 50, 20, 30);
        unpriced_measured.driver = Some("claude".into());
        mixed.runs = vec![kiro_run, unpriced_measured];

        let report = build_experiment_outcomes(None, &[mixed]);
        let outcomes = &report.arms[0].outcomes;
        assert_eq!(outcomes.merged_families, 1);
        // Token side: measured (0) + unmeasured (0) + tokens_credit_billed (1) == merged_families (1).
        assert_eq!(outcomes.tokens_per_merged_family, None);
        assert_eq!(outcomes.merged_families_tokens_unmeasured, 0);
        assert_eq!(outcomes.merged_families_tokens_credit_billed, 1);
        assert_eq!(outcomes.merged_families_input_tokens_unmeasured, 0);
        assert_eq!(outcomes.merged_families_output_tokens_unmeasured, 0);
        assert_eq!(outcomes.merged_families_cache_read_tokens_unmeasured, 0);
        assert_eq!(outcomes.merged_families_cache_creation_tokens_unmeasured, 0);
        assert_eq!(outcomes.merged_families_cache_creation_tokens_not_provided, 0);
        // Cost side: unpriced takes precedence over credit-billed so the pricing gap stays in the gate.
        assert_eq!(outcomes.estimated_usd_per_merged_family, None);
        assert_eq!(outcomes.merged_families_cost_unpriced, 1);
        assert_eq!(outcomes.merged_families_credit_billed, 0);
    }

    fn priced_staged_run(
        stage: &str,
        model: &str,
        input: i64,
        output: i64,
        cache_creation: i64,
        cache_read: i64,
    ) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id(format!("{stage}-{model}"))
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1)
            .driver("claude")
            .model(model)
            .pipeline_stage(stage)
            .input_tokens(input)
            .output_tokens(output)
            .cache_creation_tokens(cache_creation)
            .cache_read_tokens(cache_read)
            .build()
    }

    /// Runs the real engine pricing and outcome fold on synthetic merged
    /// families carrying the `terse_worker_output_instructions` aggregate
    /// token mix (treatment: 20.6M total / 110k output / 19.5M cache-read;
    /// control: 19.3M total / 104k output / 18.3M cache-read).
    ///
    /// Explicit assumption: only the total, output and cache-read means are
    /// known for this experiment, so the remaining tokens are assigned to
    /// `input_tokens` (990k treatment, 896k control) with
    /// `cache_creation_tokens = 0` at Claude Sonnet list rates.
    #[test]
    fn terse_worker_token_mix_prices_through_real_outcome_fold() {
        let mut families = Vec::new();
        for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
            let mut t = family(&[arm_val(TREATMENT)]);
            t.runs = vec![priced_staged_run(
                "filed_work",
                "claude-sonnet-5-5",
                990_000,
                110_000,
                0,
                19_500_000,
            )];
            families.push(t);

            let mut c = family(&[arm_val(CONTROL)]);
            c.runs = vec![priced_staged_run(
                "filed_work",
                "claude-sonnet-5-5",
                896_000,
                104_000,
                0,
                18_300_000,
            )];
            families.push(c);
        }
        let report = build_experiment_outcomes_with_options(
            &families,
            &ExperimentOutcomesOptions {
                experiment: Some("terse_worker_output_instructions"),
                primary_stage: Some("filed_work"),
                ..Default::default()
            },
        );
        assert!(report.comparable);
        assert_eq!(report.estimated_usd_not_comparable_reason, None);
        let t_out = &report.arms[0].outcomes;
        let c_out = &report.arms[1].outcomes;
        // Sonnet: $2/M input, $10/M output, $0.10/M cache-read.
        // Treatment: 0.990*2 + 0.110*10 + 19.5*0.10 = 1.98 + 1.10 + 1.95 = $5.03.
        // Control:   0.896*2 + 0.104*10 + 18.3*0.10 = 1.792 + 1.04 + 1.83 = $4.662.
        assert!((t_out.estimated_usd_per_merged_family.unwrap() - 5.03).abs() < 1e-6);
        assert!((c_out.estimated_usd_per_merged_family.unwrap() - 4.662).abs() < 1e-6);
        // Fifteen identical families per arm, so median and trimmed mean equal the mean.
        assert!((t_out.median_estimated_usd_per_merged_family.unwrap() - 5.03).abs() < 1e-6);
        assert!((t_out.trimmed_mean_estimated_usd_per_merged_family.unwrap() - 5.03).abs() < 1e-6);
        assert!((c_out.median_estimated_usd_per_merged_family.unwrap() - 4.662).abs() < 1e-6);
        assert!((c_out.trimmed_mean_estimated_usd_per_merged_family.unwrap() - 4.662).abs() < 1e-6);
        assert_eq!(t_out.tokens_per_merged_family, Some(20_600_000.0));
        assert_eq!(c_out.tokens_per_merged_family, Some(19_300_000.0));
        let deltas = report.deltas.as_ref().unwrap();
        assert!((deltas.estimated_usd_per_merged_family.unwrap() - 0.368).abs() < 1e-6);
        assert!((deltas.median_estimated_usd_per_merged_family.unwrap() - 0.368).abs() < 1e-6);
        assert!((deltas.trimmed_mean_estimated_usd_per_merged_family.unwrap() - 0.368).abs() < 1e-6);
        assert_eq!(deltas.tokens_per_merged_family, Some(1_300_000.0));
    }

    #[test]
    fn affected_stage_cost_delta_gates_on_stage_coverage_including_post_merge() {
        // Case 1: post_merge_review runs are 100% priced, while every family's
        // pre-merge runs are unpriced (no fully priced merged family).
        // Whole-family cost delta must be withheld, but post_merge_review
        // affected-stage cost delta must still be emitted.
        let mut post_merge_priced = Vec::new();
        for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
            let mut t = family(&[arm_val(TREATMENT)]);
            t.runs = vec![priced_staged_run("filed_work", "mystery-model", 1_000_000, 0, 0, 0)];
            t.post_merge_runs = vec![priced_staged_run(
                "post_merge_review",
                "claude-sonnet-5-5",
                1_000_000,
                0,
                0,
                0,
            )]; // $2
            post_merge_priced.push(t);

            let mut c = family(&[arm_val(CONTROL)]);
            c.runs = vec![priced_staged_run("filed_work", "mystery-model", 1_000_000, 0, 0, 0)];
            c.post_merge_runs = vec![priced_staged_run(
                "post_merge_review",
                "claude-sonnet-5-5",
                2_000_000,
                0,
                0,
                0,
            )]; // $4
            post_merge_priced.push(c);
        }
        let report = build_experiment_outcomes_with_options(
            &post_merge_priced,
            &ExperimentOutcomesOptions {
                experiment: Some("post_merge_review_slim"),
                primary_stage: Some("post_merge_review"),
                ..Default::default()
            },
        );
        assert!(report.comparable);
        assert!(report.estimated_usd_not_comparable_reason.is_some());
        let deltas = report.deltas.as_ref().unwrap();
        assert_eq!(deltas.estimated_usd_per_merged_family, None);
        let stage_deltas = deltas.affected_stage_runs.as_ref().unwrap();
        assert_eq!(stage_deltas.estimated_usd_not_comparable_reason, None);
        assert!((stage_deltas.mean_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);
        assert!((stage_deltas.median_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);

        // Case 2: family pre-merge runs are 100% priced, while 90% of treatment
        // post_merge_review runs are unpriced. Whole-family cost delta must be
        // emitted, but affected-stage cost delta must be withheld with a
        // stage-specific reason.
        let mut post_merge_unpriced = Vec::new();
        for i in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
            let mut t = family(&[arm_val(TREATMENT)]);
            t.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
            let pm_model = if i == 0 { "claude-sonnet-5-5" } else { "mystery-model" };
            t.post_merge_runs = vec![priced_staged_run("post_merge_review", pm_model, 1_000_000, 0, 0, 0)];
            post_merge_unpriced.push(t);

            let mut c = family(&[arm_val(CONTROL)]);
            c.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 2_000_000, 0, 0, 0)];
            c.post_merge_runs = vec![priced_staged_run(
                "post_merge_review",
                "claude-sonnet-5-5",
                2_000_000,
                0,
                0,
                0,
            )];
            post_merge_unpriced.push(c);
        }
        let report2 = build_experiment_outcomes_with_options(
            &post_merge_unpriced,
            &ExperimentOutcomesOptions {
                experiment: Some("post_merge_review_slim"),
                primary_stage: Some("post_merge_review"),
                ..Default::default()
            },
        );
        assert!(report2.comparable);
        assert_eq!(report2.estimated_usd_not_comparable_reason, None);
        let deltas2 = report2.deltas.as_ref().unwrap();
        assert!((deltas2.estimated_usd_per_merged_family.unwrap() - -2.0).abs() < 1e-6);
        let stage_deltas2 = deltas2.affected_stage_runs.as_ref().unwrap();
        assert_eq!(stage_deltas2.mean_estimated_usd_per_run, None);
        assert_eq!(stage_deltas2.median_estimated_usd_per_run, None);
        let reason = stage_deltas2
            .estimated_usd_not_comparable_reason
            .as_deref()
            .expect("stage-specific not-comparable reason expected");
        assert!(reason.contains("unpriced affected-stage runs"), "{reason}");
    }

    #[test]
    fn stage_cost_deltas_isolate_primary_stage_from_whole_family_cost() {
        let mut families = Vec::new();
        for _ in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
            // Treatment: filed_work = $2 (1M input), pre_merge_review = $8 (4M input) -> family $10.
            let mut t = family(&[arm_val(TREATMENT)]);
            t.runs = vec![
                priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0),
                priced_staged_run("pre_merge_review", "claude-sonnet-5-5", 4_000_000, 0, 0, 0),
            ];
            families.push(t);

            // Control: filed_work = $4 (2M input), pre_merge_review = $2 (1M input) -> family $6.
            let mut c = family(&[arm_val(CONTROL)]);
            c.runs = vec![
                priced_staged_run("filed_work", "claude-sonnet-5-5", 2_000_000, 0, 0, 0),
                priced_staged_run("pre_merge_review", "claude-sonnet-5-5", 1_000_000, 0, 0, 0),
            ];
            families.push(c);
        }
        let report = build_experiment_outcomes_with_options(
            &families,
            &ExperimentOutcomesOptions {
                experiment: Some("alpha"),
                primary_stage: Some("filed_work"),
                ..Default::default()
            },
        );
        let deltas = report.deltas.as_ref().unwrap();
        // Whole-family cost rose by +$4, while primary stage filed_work fell by -$2.
        assert!((deltas.estimated_usd_per_merged_family.unwrap() - 4.0).abs() < 1e-6);
        let filed = deltas
            .stage_tokens
            .iter()
            .find(|entry| entry.stage == "filed_work")
            .unwrap();
        assert!((filed.mean_estimated_usd_per_merged_family.unwrap() - -2.0).abs() < 1e-6);
        assert!((filed.median_estimated_usd_per_merged_family.unwrap() - -2.0).abs() < 1e-6);
        let review = deltas
            .stage_tokens
            .iter()
            .find(|entry| entry.stage == "pre_merge_review")
            .unwrap();
        assert!((review.mean_estimated_usd_per_merged_family.unwrap() - 6.0).abs() < 1e-6);
    }

    #[test]
    fn post_merge_review_sonnet_outcomes_report_stage_cost_findings_and_followup_dispositions() {
        let mut families = Vec::new();
        for i in 0..MIN_COMPARABLE_FAMILIES_PER_ARM {
            let mut t = family(&[arm_val(TREATMENT)]);
            t.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
            t.post_merge_runs = vec![priced_staged_run(
                "post_merge_review",
                "claude-sonnet-5-5",
                1_000_000,
                0,
                0,
                0,
            )]; // $2
            t.post_merge_reviews = 1;
            t.post_merge_findings = 2;
            t.followups = 1;
            t.post_merge_followups_confirmed = u64::from(i < 9); // 9/15 = 0.60
            t.post_merge_followups_rejected = u64::from(i >= 12); // 3/15 = 0.20
            families.push(t);

            let mut c = family(&[arm_val(CONTROL)]);
            c.runs = vec![priced_staged_run("filed_work", "claude-sonnet-5-5", 1_000_000, 0, 0, 0)];
            c.post_merge_runs = vec![priced_staged_run(
                "post_merge_review",
                "claude-opus-5-5",
                1_000_000,
                0,
                0,
                0,
            )]; // $4
            c.post_merge_reviews = 1;
            c.post_merge_findings = 3;
            c.followups = 1;
            c.post_merge_followups_confirmed = u64::from(i < 12); // 12/15 = 0.80
            c.post_merge_followups_rejected = u64::from(i >= 13); // 2/15 = 0.1333...
            families.push(c);
        }

        let report = build_experiment_outcomes_with_options(
            &families,
            &ExperimentOutcomesOptions {
                experiment: Some("post_merge_review_sonnet"),
                primary_stage: Some("post_merge_review"),
                guardrail: Some(boss_feature_flags::GuardrailSample::QualifyingRuns),
                ..Default::default()
            },
        );
        assert!(report.comparable);
        let t = &arm(&report, TREATMENT).outcomes;
        let c = &arm(&report, CONTROL).outcomes;
        assert_eq!(t.post_merge_reviews, 15);
        assert_eq!(t.post_merge_findings, 30);
        assert_eq!(t.post_merge_findings_per_review, Some(2.0));
        assert_eq!(t.post_merge_followups, 15);
        assert_eq!(t.post_merge_followups_confirmed, 9);
        assert_eq!(t.post_merge_followups_rejected, 3);
        assert!((t.post_merge_followups_confirmed_per_merged_pr.unwrap() - 0.6).abs() < 1e-9);
        assert!((t.post_merge_followups_rejected_per_merged_pr.unwrap() - 0.2).abs() < 1e-9);

        assert_eq!(c.post_merge_findings_per_review, Some(3.0));
        assert!((c.post_merge_followups_confirmed_per_merged_pr.unwrap() - 0.8).abs() < 1e-9);

        let deltas = report.deltas.as_ref().unwrap();
        assert!((deltas.post_merge_findings_per_review.unwrap() - -1.0).abs() < 1e-9);
        assert!((deltas.post_merge_followups_confirmed_per_merged_pr.unwrap() - -0.2).abs() < 1e-9);
        assert!((deltas.post_merge_followups_rejected_per_merged_pr.unwrap() - (1.0 / 15.0)).abs() < 1e-9);
        let stage_deltas = deltas.affected_stage_runs.as_ref().unwrap();
        assert!((stage_deltas.mean_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);
        assert!((stage_deltas.median_estimated_usd_per_run.unwrap() - -2.0).abs() < 1e-6);
    }
}
