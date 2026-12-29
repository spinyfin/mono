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
mod slot_time;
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

fn enrolment<'a>(
    family: &'a FamilyOutcomeRecord,
    applicable_drivers: Option<&[&str]>,
    enrol_kiro: bool,
) -> Enrolment<'a> {
    experiment_enrolment(
        &family.launch_arms,
        family.first_driver.as_deref(),
        applicable_drivers,
        enrol_kiro,
    )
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
#[derive(Debug, Clone, bon::Builder)]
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
    /// Optional override for the derived per-credit dollar rate.
    pub kiro_usd_per_credit: Option<f64>,
    /// When false, a family first launched on Kiro is NotApplicable at readout
    /// regardless of declared scope. Matches `kiro_experiment_enrolment`
    /// (default on).
    #[builder(default = true)]
    pub enrol_kiro: bool,
}

impl Default for ExperimentOutcomesOptions<'_> {
    fn default() -> Self {
        Self {
            legacy_live_verdict: false,
            event_records: None,
            guardrail: None,
            qualification_source: None,
            expected_treatment_share: None,
            observed_at_epoch_s: None,
            experiment: None,
            primary_stage: None,
            run_predicate_label: None,
            has_run_predicate: false,
            reached_stage: false,
            applicable_drivers: None,
            since_epoch_s: None,
            until_epoch_s: None,
            quota_calibration: None,
            kiro: None,
            enrol_kiro: true,
            kiro_usd_per_credit: None,
        }
    }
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
    let kiro_usd_per_credit = options
        .kiro_usd_per_credit
        .unwrap_or(boss_cost_pricing::KIRO_USD_PER_CREDIT);
    let scoped_drivers = experiment.and(options.applicable_drivers);
    let (mut mixed, mut stopped, mut not_enrolled, mut not_applicable, mut not_recorded) =
        (0u64, 0u64, 0u64, 0u64, 0u64);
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
            let arm = match enrolment(family, scoped_drivers, options.enrol_kiro) {
                Enrolment::Arm(arm) => arm,
                Enrolment::NotApplicable => "not_applicable",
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
        match enrolment(family, scoped_drivers, options.enrol_kiro) {
            Enrolment::NotEnrolled => not_enrolled += 1,
            Enrolment::NotRecorded => not_recorded += 1,
            Enrolment::NotApplicable => not_applicable += 1,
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
                experiment.is_some(),
                options,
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
    if families.iter().any(|family| {
        family
            .runs
            .iter()
            .any(|run| run.driver.as_deref() == Some(boss_protocol::DRIVER_SLUG_KIRO) && run.provider_credits.is_some())
    }) {
        report_notes.push(format!(
            "Kiro provider credits are valued in estimated USD as a derived view (credits at ${}/credit, credits × rate; not token list prices or billing); credits stay stored separately and are never converted into tokens or added to token totals.",
            kiro_usd_per_credit
        ));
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
        .maybe_worker_slot_minutes_per_merged_family(comparable_delta(
            treatment.worker_slot_measured_families == Some(treatment.merged_families)
                && control.worker_slot_measured_families == Some(control.merged_families),
            treatment.worker_slot_minutes_per_merged_family,
            control.worker_slot_minutes_per_merged_family,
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
    experiment_read: bool,
    options: &ExperimentOutcomesOptions<'_>,
) -> ArmOutcomes {
    let kiro_usd_per_credit = options
        .kiro_usd_per_credit
        .unwrap_or(boss_cost_pricing::KIRO_USD_PER_CREDIT);
    let (quota_share, kiro_quota_share) = quota_share::for_arm(
        scoped_merged(cohort, stage_scope, reached_stage),
        options.quota_calibration,
        options.kiro,
    );
    ArmOutcomes {
        arm: arm.to_owned(),
        outcomes: metrics_scoped(cohort, stage_scope, reached_stage, experiment_read, kiro_usd_per_credit),
        by_driver: by_driver_scoped(cohort, stage_scope, reached_stage, experiment_read, kiro_usd_per_credit),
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
    by_driver_scoped(cohort, None, false, false, boss_cost_pricing::KIRO_USD_PER_CREDIT)
}

fn by_driver_scoped(
    cohort: &[&FamilyOutcomeRecord],
    stage_scope: Option<StageScope<'_>>,
    reached_stage: bool,
    experiment_read: bool,
    kiro_usd_per_credit: f64,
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
            outcomes: metrics_scoped(
                &families,
                stage_scope,
                reached_stage,
                experiment_read,
                kiro_usd_per_credit,
            ),
        })
        .collect()
}

pub(super) fn metrics(cohort: &[&FamilyOutcomeRecord]) -> FamilyOutcomeMetrics {
    metrics_scoped(cohort, None, false, false, boss_cost_pricing::KIRO_USD_PER_CREDIT)
}

pub(super) fn metrics_with_kiro_rate(
    cohort: &[&FamilyOutcomeRecord],
    kiro_usd_per_credit: f64,
) -> FamilyOutcomeMetrics {
    metrics_scoped(cohort, None, false, false, kiro_usd_per_credit)
}

fn metrics_scoped(
    enrolled: &[&FamilyOutcomeRecord],
    stage_scope: Option<StageScope<'_>>,
    reached_stage: bool,
    experiment_read: bool,
    kiro_usd_per_credit: f64,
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
        affected_stage_runs = Some(cost::affected_stage_run_stats(&qualifying, scope, kiro_usd_per_credit));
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
    let slot_seconds = slot_time::samples(&merged);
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
            fold_record(&mut cost, run, false, kiro_usd_per_credit, &mut gaps);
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
    let arm_cost = cost::fold_arm_cost(cohort, &merged, kiro_usd_per_credit);
    let stage_tokens = stage_token_rows(&family_stage_tokens, &arm_cost.family_stage_usd);
    let family_usd = arm_cost.family_usd;
    // Credit-billed families have no token classes; they are counted apart.
    let token_billed_merged = merged_families - credit_billed_families;
    FamilyOutcomeMetrics::builder()
        .maybe_closed_unmerged_families(experiment_read.then(|| {
            cohort
                .iter()
                .filter(|family| family.pr_outcome.as_deref() == Some("closed_unmerged"))
                .count() as u64
        }))
        .maybe_worker_slot_minutes_per_merged_family(cost::mean(&slot_seconds).map(|seconds| seconds / 60.0))
        .worker_slot_measured_families(slot_seconds.len() as u64)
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
            "Estimated cost per merged family is an API-equivalent list-price estimate from the engine pricing table (as of {}), not billing. Each run is priced from its model and four token classes (input, output, cache creation, cache read). A run whose model has no table entry, or that recorded no single model version, is unpriced, never $0; a family with any unpriced run is left out of the cost mean. Kiro has no per-token price: its stored provider credits are valued in estimated USD at a configured per-credit rate (default $0.04/credit, from Kiro's published add-on credit price; a derived view, not billing truth or token list prices), so Kiro runs enter the cost mean while staying out of every token mean. A Kiro run with no recorded credit amount is counted as credit-billed and is outside the unpriced share. Runs that ended before an agent launched called no model and are counted as never launched. The whole-family cost delta is withheld when either arm's unpriced share of measured runs or unpriced share of token-billed merged families exceeds {:.0}%; affected-stage per-run cost deltas are gated independently on that stage's own priced/unpriced runs.",
            boss_cost_pricing::PRICING_TABLE_AS_OF,
            cost::MAX_UNPRICED_SHARE_FOR_COST_DELTA * 100.0,
        ),
        "Tokens, output tokens, input tokens, cache-creation tokens and cache-read tokens per merged family average only merged families whose every run, up to the merge, recorded that figure, with excluded counts reported; a cache-creation count the family's drivers do not provide is reported apart from one that should have been recorded; missing classes and unmeasured runs are never priced as zero. The median and the trimmed mean (highest and lowest 10% of families dropped, rounded down) are over the same families; one runaway family moves the mean but not them. Per-stage means count a family that ran nothing in a stage as zero, so they add up to the mean. Post-merge reviews run after the merge and are not in these figures: read them with `boss cost rows`.".into(),
        "Estimated % of weekly quota per merged family is fitted from the stored quota-weight calibration (boss cost quota-weights), not a provider figure. Tokens are grouped by the driver of each run. Each weekly allowance of a driver is its own pool and is never added to another; agy and agy-3p are separate. Kiro is credits over the plan allowance, never tokens.".into(),
    ]);
    notes
}

#[cfg(test)]
mod tests;
