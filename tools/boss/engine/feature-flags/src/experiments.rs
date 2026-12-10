//! Experiment registry: the one way to start, split and stop a token-spend
//! experiment.
//!
//! An experiment is one [`ExperimentSpec`] in [`crate::EXPERIMENT_REGISTRY`] plus flags in
//! the ordinary [`crate::REGISTRY`], category [`EXPERIMENT_FLAG_CATEGORY`]:
//!
//! | Flag                | Default | Effect                                                                                     |
//! | ------------------- | ------- | ------------------------------------------------------------------------------------------ |
//! | `<key>`             | off     | The experiment's own switch. Off: every family gets today's behaviour and nothing is recorded. |
//! | `<key>_ab_split`    | on      | On: half of PR families are treated. Off: every family is treated.                          |
//! | `token_experiments` | on      | Master switch. Off: every experiment resolves to off at once.                               |
//!
//! This is the just-in-time conflict-resolution pair
//! ([`crate::ConflictDeferralArm`]) generalised, with a master switch of the
//! kind `worker_proposals` already is for the proposal seams.
//!
//! The functions here are pure: they take flag values and a bucket and return
//! an answer. The bucket is a hash of the PR family and the experiment key,
//! computed by the work database (`boss_work_db::experiment_bucket`), so this
//! crate gains no dependency and an execution's arm can be recomputed from its
//! family id alone.
//!
//! What an execution actually launched under is the arm set recorded in its
//! launch record, not what the flags say now. [`ExperimentArmSet`] is that
//! record's canonical text encoding.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::flags::*;
use crate::{EXPERIMENT_REGISTRY, FeatureFlagsStore};

/// Debug-pane category of every experiment flag, including the master switch.
pub const EXPERIMENT_FLAG_CATEGORY: &str = "experiments";

/// Families whose bucket is below this limit are treated, the rest are
/// control. Fixed at half: the variance of a difference between two arms is
/// smallest at an equal split, and a changeable share would have to be
/// recorded with every arm.
pub const TREATMENT_BUCKET_LIMIT: u8 = 50;

/// Key of the dropped `batched_search` experiment. Its flags and treatment
/// are gone and it holds no lane. Recorded arms still read through
/// `boss cost experiment batched_search`.
pub const BATCHED_SEARCH_EXPERIMENT: &str = "batched_search";

/// Historical key of the Claude auto-compact experiment. Adopted on 2026-12-01
/// as the unconditional default (200k window and compact instructions). The
/// key is never reused; launch records still carry it for historical reads.
pub const WORKER_AUTOCOMPACT_EXPERIMENT: &str = "worker_autocompact";

/// Historical key of the adopted slim Standard worker rules and brief.
/// Never reused; recorded arms remain available to outcome readouts.
pub const SLIM_WORKER_BRIEF_EXPERIMENT: &str = "slim_worker_brief";

/// A surface on which at most one splitting experiment or trial occupies the
/// lane at a time. An experiment treating every family does not hold the lane,
/// so a later split can run on top of it. A trial is always a split at its
/// compiled-in share, so one trial occupies [`Self::Routing`] at a time.
///
/// Two experiments that rewrite the same instructions, or reshape the same
/// review, cannot be told apart by any amount of careful assignment, because
/// the treated run received both. Lanes with no split flag stay exclusive
/// whenever more than one candidate would otherwise run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExperimentLane {
    /// The rules and brief text a Standard worker is given.
    WorkerPrompt,
    /// Which pre-merge reviews run, their shape, and what they mint.
    PreMergeReview,
    /// Whether a post-merge review runs, its shape, and what it mints.
    PostMergeReview,
    /// How the coordinator's context is bounded.
    CoordinatorContext,
    /// A measured share of eligible work for a new driver, model, or role.
    /// Occupied by declared [`crate::RouteTrialSpec`]s; one trial splits in
    /// this lane at a time.
    Routing,
}

impl ExperimentLane {
    /// Stable name for reports and the operator doc.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkerPrompt => "worker_prompt",
            Self::PreMergeReview => "pre_merge_review",
            Self::PostMergeReview => "post_merge_review",
            Self::CoordinatorContext => "coordinator_context",
            Self::Routing => "routing",
        }
    }
}

/// Experiment pairs that must not split together, as `(holder, held)`: while
/// `holder` splits, a splitting `held` resolves to off. For a pair that would
/// mix readouts but cannot share a lane, because the lane would also hold
/// other experiments back. Pairs must not form a cycle.
pub const EXCLUSIVE_PAIRS: &[(&str, &str)] = &[
    (CODEX_REASONING_EFFORT_EXPERIMENT, REVIEW_FIX_SEVERITY_BAR_EXPERIMENT),
    (CODEX_REASONING_EFFORT_EXPERIMENT, SINGLE_REVIEW_PASS_EXPERIMENT),
];

/// Which drivers an experiment applies to.
///
/// A driver-scoped experiment only enrols PR families whose first launched
/// execution runs on an applicable driver (other launches record
/// [`ExperimentArm::NotApplicable`]), and the outcomes report compares
/// treatment against control only within those drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicableDrivers {
    /// Affects launches across every driver, or pipeline stages independent of
    /// which driver authored the PR (for example review batches or review
    /// guides).
    All,
    /// Affects only PR families whose first launched execution runs on one of
    /// these driver slugs.
    Only(&'static [&'static str]),
}

impl ApplicableDrivers {
    /// Whether `driver` is inside this token experiment's applicable set.
    pub fn includes(self, driver: &str) -> bool {
        // Kiro reports credits, never tokens, so token experiments exclude it.
        // Bedrock reports four token classes with metered Ergo list prices.
        if driver == "kiro" {
            return false;
        }
        match self {
            Self::All => true,
            Self::Only(drivers) => drivers.contains(&driver),
        }
    }

    /// The explicit applicable driver slugs when driver-scoped, or `None` when
    /// all drivers apply.
    pub fn drivers(self) -> Option<&'static [&'static str]> {
        match self {
            Self::All => None,
            Self::Only(drivers) => Some(drivers),
        }
    }
}

/// One experiment's registry entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct ExperimentSpec {
    /// What treatment does differently from control, in one or two sentences.
    /// Shown in experiment listings and readouts; registration rejects an
    /// empty one.
    pub description: &'static str,
    /// Stable key. Names one treatment for the life of the key: changing a
    /// threshold is a new key, and a key is never reused once adopted or
    /// dropped. Also the name of the experiment's own flag.
    pub key: &'static str,
    /// The lane the experiment holds while it runs, or `None` when it may
    /// overlap anything (a launch flag, a tool guard, a model choice for one
    /// role). Independent assignment keeps such experiments apart instead.
    pub lane: Option<ExperimentLane>,
    /// Flags that must be on for the experiment to run. With one
    /// off the experiment resolves to off and records nothing.
    pub requires: &'static [&'static str],
    /// Whether the experiment has a `<key>_ab_split` flag. When `false` it
    /// treats every family while it is on, with no control arm. For singletons
    /// such as the coordinator, which are compared week against week.
    pub splits: bool,
    /// What the treatment is expected to touch: the pipeline stage it moves
    /// and the drivers it applies to.
    pub focus: ExperimentFocus,
}

impl ExperimentSpec {
    /// Whether the experiment compares a treatment arm against a control arm:
    /// it has a `<key>_ab_split` flag to draw them with. The coordinator lane
    /// never does, whatever `splits` says.
    pub fn has_comparison_arms(&self) -> bool {
        self.splits && self.lane != Some(ExperimentLane::CoordinatorContext)
    }
}

/// Run-level predicate narrowing which runs within an experiment's
/// [`ExperimentFocus::primary_stage`] the treatment actually changes.
///
/// Evaluated at launch against the un-overridden launch inputs (independent of
/// the family's arm) and recorded on each `work_runs` row so both treatment
/// and control runs matching the predicate can be identified at readout time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExperimentRunPredicate {
    /// An engine-minted CI-fix revision carrying failing-check evidence
    /// (minted with `ReasoningMode::Standard`).
    CiFixStandardReasoning,
    /// A Codex coding execution on a work item with `ReasoningMode::Standard`
    /// (never `investigation`).
    CodexStandardReasoning,
}

impl ExperimentRunPredicate {
    /// Human-readable description of the predicate for CLI and app readouts.
    pub fn label(self) -> &'static str {
        match self {
            Self::CiFixStandardReasoning => "Standard CI-fix revision with failing-check evidence",
            Self::CodexStandardReasoning => "Codex standard-reasoning work item",
        }
    }

    /// Whether PR-family enrolment requires the family root work item to have
    /// `standard` reasoning (non-`standard` families record `not_applicable`
    /// instead of drawing an arm).
    pub const fn enrolls_only_standard_reasoning(self) -> bool {
        match self {
            Self::CiFixStandardReasoning => false,
            Self::CodexStandardReasoning => true,
        }
    }
}

/// Population used by the documented rate guardrail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardrailSample {
    Families,
    MergedFamilies,
    QualifyingRuns,
}

/// Source of recorded launch eligibility, independent of arm assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualificationSource {
    #[default]
    PrimaryStage,
    ExperimentMatches,
    InvestigationRouting,
}

impl QualificationSource {
    /// UTC timestamp when launch-time recording for this qualification source
    /// landed on `main` (`None` when stage-level provenance has always been
    /// derivable from execution/task rows). Historical runs before this cutoff
    /// cannot be backfilled because launch-time mutable task inputs (`reasoning`,
    /// `effort_level`, `model_override`, `design_reasoning_effort_xhigh`) were
    /// not snapshotted per run.
    pub const fn recorded_since_utc(self) -> Option<&'static str> {
        match self {
            Self::PrimaryStage => None,
            Self::ExperimentMatches => Some("2026-12-03T17:50:39Z"),
            Self::InvestigationRouting => Some("2026-12-04T05:53:40Z"),
        }
    }

    /// Unix epoch seconds matching [`Self::recorded_since_utc`].
    pub const fn recorded_since_epoch_s(self) -> Option<i64> {
        match self {
            Self::PrimaryStage => None,
            Self::ExperimentMatches => Some(1_796_320_239),
            Self::InvestigationRouting => Some(1_796_363_620),
        }
    }
}

/// Token statistic an experiment's headline outcome uses.
///
/// Most treatments act before merge, so the report's primary comparison is
/// that stage's tokens per finished (merged) family. A stage that happens only
/// after merge has no pre-merge family total and keeps a per-run comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExperimentPrimaryMetric {
    TokensPerFinishedFamily,
    TokensPerRun,
}

/// Select the headline metric from the stage's position in the family
/// lifecycle. Keeping this in the engine registry layer makes the choice
/// explicit for every experiment whose focus names a primary stage.
pub fn primary_metric_for_stage(stage: &str) -> ExperimentPrimaryMetric {
    match stage {
        "post_merge_review" | "post_merge_follow_up" => ExperimentPrimaryMetric::TokensPerRun,
        _ => ExperimentPrimaryMetric::TokensPerFinishedFamily,
    }
}

/// Where an experiment's treatment takes effect, grouped so the registry
/// entry stays small and a const-constructible literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExperimentFocus {
    pub guardrail: Option<GuardrailSample>,
    pub qualification_source: QualificationSource,
    /// The pipeline stage (a `pipeline_stage` usage dimension value) in which
    /// the treatment is expected to move tokens. Outcome readouts show this
    /// stage's delta first: a whole-family total is dominated by the stages the
    /// experiment does not touch, so a real saving in the primary stage can be
    /// invisible there. Every registered value must name a known stage; the
    /// usage-report crate's tests enforce it.
    pub primary_stage: &'static str,
    /// Which drivers this experiment's treatment actually affects.
    pub applicable_drivers: ApplicableDrivers,
    /// Optional run-level predicate narrowing the affected runs within
    /// `primary_stage`. `None` means every run in `primary_stage` is affected.
    pub run_predicate: Option<ExperimentRunPredicate>,
}

impl ExperimentFocus {
    /// The primary outcome statistic used by experiment verdicts for this
    /// focus. Per-run is reserved for stages that cannot be represented in
    /// the report's pre-merge per-finished-family stage totals.
    pub fn primary_metric(&self) -> ExperimentPrimaryMetric {
        primary_metric_for_stage(self.primary_stage)
    }
}

/// Name of the flag that switches `key` between half of families and all.
pub fn ab_split_flag_name(key: &str) -> String {
    format!("{key}_ab_split")
}

/// Whether `flag_name` is a token-experiment flag: either an active
/// experiment's own key or its `_ab_split` companion.
///
/// Derived from [`EXPERIMENT_REGISTRY`] so new experiments are covered
/// automatically and non-experiment flags (including `token_experiments`)
/// return `false`.
pub fn is_token_experiment_flag(flag_name: &str) -> bool {
    EXPERIMENT_REGISTRY
        .iter()
        .any(|spec| spec.key == flag_name || (spec.splits && ab_split_flag_name(spec.key) == flag_name))
}

/// Retired first window; preserves the historical Claude-only read filter.
pub(crate) const RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT: &str = "claude_lean_environment";

/// Registry entry for `key`, if it is currently registered.
pub fn experiment_spec(key: &str) -> Option<ExperimentSpec> {
    EXPERIMENT_REGISTRY.iter().find(|spec| spec.key == key).copied()
}

/// Immutable reporting metadata, preferring the live spec while it exists.
/// Retired focus never registers flags, assigns arms, or occupies a lane.
pub fn experiment_reporting_focus(key: &str) -> Option<ExperimentFocus> {
    experiment_spec(key)
        .map(|spec| spec.focus)
        .or_else(|| retired_experiment(key).and_then(|entry| entry.reporting_focus))
}

/// Applicable drivers declared for a key in the complete experiment registry.
pub fn experiment_applicable_drivers(key: &str) -> ApplicableDrivers {
    experiment_spec(key)
        .map(|spec| spec.focus.applicable_drivers)
        .or_else(|| retired_experiment(key).map(|spec| spec.applicable_drivers))
        .unwrap_or(ApplicableDrivers::All)
}

/// Run-level predicate declared for a key in the complete experiment registry.
pub fn experiment_run_predicate(key: &str) -> Option<ExperimentRunPredicate> {
    experiment_spec(key).and_then(|spec| spec.focus.run_predicate)
}

/// Version number of `key`, derived from its predecessor chain in
/// [`RETIRED_EXPERIMENTS`] (1 for an initial experiment, 2 for its first
/// restarted successor, and so on). Bounded by `RETIRED_EXPERIMENTS.len()`.
pub fn experiment_version(key: &str) -> u32 {
    let mut version = 1u32;
    let mut current = key;
    for _ in 0..RETIRED_EXPERIMENTS.len() {
        let Some(prev) = RETIRED_EXPERIMENTS
            .iter()
            .find(|retired| retired.successor == Some(current))
        else {
            break;
        };
        version += 1;
        current = prev.key;
    }
    version
}

/// All active experiments in lane-priority order.
pub use crate::EXPERIMENT_REGISTRY as EXPERIMENTS;

/// Why a retired experiment is no longer in [`EXPERIMENTS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredExperimentOutcome {
    /// The treatment is now the unconditional default.
    Adopted,
    /// The treatment was dropped; today's behaviour is the former control.
    Dropped,
    /// Closed without an outcome decision and restarted under a fresh key.
    Restarted,
}

/// An experiment that was adopted, dropped or restarted. Keys are never reused.
/// [`crate::FeatureFlagsStore::list_experiments`] omits them; `boss cost
/// experiment <key>` still reports recorded arms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RetiredExperiment {
    /// Snapshot of the live focus at retirement, when preserved for historical reports.
    pub reporting_focus: Option<ExperimentFocus>,
    /// Drivers affected by the historical treatment; used when reading old arms.
    pub applicable_drivers: ApplicableDrivers,
    /// The key that was registered while the experiment ran.
    pub key: &'static str,
    /// UTC calendar day the experiment closed (`YYYY-MM-DD`).
    pub on: &'static str,
    /// Whether the treatment became the default, was removed or was restarted.
    pub outcome: RetiredExperimentOutcome,
    /// The key that replaced this one when the experiment was re-run as a new
    /// version (a change to how a treatment is delivered is a new key, so runs
    /// under the two versions are reported separately). `None` when nothing
    /// replaced it.
    pub successor: Option<&'static str>,
}

/// Experiments that have closed, in retirement order.
pub const RETIRED_EXPERIMENTS: &[RetiredExperiment] = crate::flags::retired::GENERATED;

/// The retired-experiment record for `key`, if its window closed.
pub fn retired_experiment(key: &str) -> Option<&'static RetiredExperiment> {
    RETIRED_EXPERIMENTS.iter().find(|entry| entry.key == key)
}

/// Whether `key` names a closed experiment whose recorded arms still read.
pub fn is_retired_experiment(key: &str) -> bool {
    retired_experiment(key).is_some()
}

/// What the flags say an experiment is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExperimentState {
    /// Not running: its own flag, the master switch or a required flag is
    /// off, or the key is not registered.
    Off,
    /// Switched on and splitting, but another experiment in the same lane is
    /// also splitting and has higher priority. Resolves to off.
    Held {
        /// The experiment that holds the lane.
        holder: &'static str,
    },
    /// Running on half of PR families; the rest are control.
    Split,
    /// Running on every PR family.
    All,
}

impl ExperimentState {
    /// Whether launches are assigned an arm.
    pub fn is_running(self) -> bool {
        matches!(self, Self::Split | Self::All)
    }
}

/// Declares [`ExperimentArm`] and its `ALL` list from one variant list, so
/// a new variant cannot be left out of `ALL`.
macro_rules! experiment_arm_enum {
    ($(#[$em:meta])* pub enum $name:ident { $( $(#[$vm:meta])* $variant:ident ),+ $(,)? }) => {
        $(#[$em])*
        pub enum $name { $( $(#[$vm])* $variant ),+ }

        impl $name {
            /// Every stored arm, generated from the enum definition so a new
            /// variant is covered the day it is added.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
        }
    };
}

experiment_arm_enum! {
/// One arm of one experiment for one PR family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExperimentArm {
    /// Today's behaviour, recorded as explicitly as treatment.
    Control,
    /// The change under test.
    Treatment,
    /// The experiment was running at this execution's first launch and had
    /// been turned off by a later run's. Such executions, and their families,
    /// are left out of every comparison.
    Stopped,
    /// The experiment was running at this execution's first launch, but the
    /// family's first launched execution ran on a driver outside the
    /// experiment's [`ApplicableDrivers`]. Never treated and never counted as
    /// control.
    NotApplicable,
    /// The family was first assigned while the experiment was treating every
    /// family (its split was off). It runs the treatment, but it was never
    /// drawn against a control, so it is in neither comparison arm.
    Unsplit,
    /// The experiment was running at the family's first assignment, but the
    /// family cannot run its treatment (for example its repository lacks what
    /// the treatment needs). Decided before an arm is drawn, so the family is
    /// never treated and never counted as control, whatever its bucket.
    NotEligible,
}
}

impl ExperimentArm {
    /// Stable value in the launch record.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Treatment => "treatment",
            Self::Stopped => "stopped",
            Self::NotApplicable => "not_applicable",
            Self::Unsplit => "unsplit",
            Self::NotEligible => "not_eligible",
        }
    }

    /// Inverse of [`Self::as_str`].
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "control" => Some(Self::Control),
            "treatment" => Some(Self::Treatment),
            "stopped" => Some(Self::Stopped),
            "not_applicable" => Some(Self::NotApplicable),
            "unsplit" => Some(Self::Unsplit),
            "not_eligible" => Some(Self::NotEligible),
            _ => None,
        }
    }

    /// Whether a launch under this arm runs the experiment's treatment:
    /// [`Self::Treatment`], and [`Self::Unsplit`], which is the same change
    /// applied outside the comparison.
    pub fn is_treated(self) -> bool {
        matches!(self, Self::Treatment | Self::Unsplit)
    }
}

fn candidate(spec: &ExperimentSpec, flag: &dyn Fn(&str) -> bool) -> bool {
    flag(TOKEN_EXPERIMENTS_FLAG) && flag(spec.key) && spec.requires.iter().all(|required| flag(required))
}

/// Whether `spec` is splitting traffic under `flag`, before lanes and
/// [`EXCLUSIVE_PAIRS`] are applied.
///
/// Only experiments that are actually splitting traffic occupy a lane. An
/// experiment treating every family (`splits` is true and the split flag is
/// off) keeps applying treatment and does not keep another experiment out of
/// the lane. Experiments with no split flag occupy the lane whenever they
/// would otherwise run, so coordinator-lane alternatives stay exclusive. An
/// experiment held back by a missing required flag does not occupy either.
fn wants_to_split(spec: &ExperimentSpec, flag: &dyn Fn(&str) -> bool) -> bool {
    if !candidate(spec, flag) {
        return false;
    }
    if spec.splits {
        flag(&ab_split_flag_name(spec.key))
    } else {
        true
    }
}

/// The experiment in [`EXCLUSIVE_PAIRS`] whose split is holding `key` back.
fn pair_holder(specs: &[ExperimentSpec], key: &str, flag: &dyn Fn(&str) -> bool) -> Option<&'static str> {
    EXCLUSIVE_PAIRS
        .iter()
        .find(|(holder, held)| *held == key && experiment_state(specs, holder, flag) == ExperimentState::Split)
        .map(|(holder, _)| *holder)
}

/// Resolve what `key` is doing from flag values, in `specs`.
///
/// `flag` answers whether a registered flag is on. An unregistered key is
/// [`ExperimentState::Off`]. The lane rule is enforced here: only experiments
/// that are splitting traffic compete for a lane, first-registered wins, so
/// one treating every family, held back by a missing required flag or held by
/// an [`EXCLUSIVE_PAIRS`] partner does not keep another out of it.
pub fn experiment_state(specs: &[ExperimentSpec], key: &str, flag: &dyn Fn(&str) -> bool) -> ExperimentState {
    let Some(spec) = specs.iter().find(|spec| spec.key == key) else {
        return ExperimentState::Off;
    };
    if !candidate(spec, flag) {
        return ExperimentState::Off;
    }
    if wants_to_split(spec, flag) {
        if let Some(holder) = pair_holder(specs, spec.key, flag) {
            return ExperimentState::Held { holder };
        }
        if let Some(lane) = spec.lane
            && let Some(holder) = specs.iter().find(|other| {
                other.lane == Some(lane) && wants_to_split(other, flag) && pair_holder(specs, other.key, flag).is_none()
            })
            && holder.key != spec.key
        {
            return ExperimentState::Held { holder: holder.key };
        }
    }
    if spec.lane == Some(ExperimentLane::CoordinatorContext) {
        // One coordinator at a time: no concurrent control and no split flag.
        // A mis-registered `splits: true` still resolves All, never Split.
        return ExperimentState::All;
    }
    if spec.splits && flag(&ab_split_flag_name(spec.key)) {
        ExperimentState::Split
    } else {
        ExperimentState::All
    }
}

/// Where an experiment stands, as `boss cost experiment` lists it.
///
/// [`ExperimentState`] answers "does a launch get an arm", so it folds every
/// reason an experiment is not running into [`ExperimentState::Off`]. The
/// listing distinguishes an experiment that is switched on but waiting on a
/// required flag from one that is switched off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExperimentListState {
    /// Not running: its own flag or the master switch is off.
    Off,
    /// Switched on, but these required flags are off, so it resolves to off.
    WaitingOn(Vec<&'static str>),
    /// Switched on and splitting, but another experiment holds its lane.
    Held {
        /// The experiment that holds the lane.
        holder: &'static str,
    },
    /// Running on half of PR families.
    Split,
    /// Running on every PR family.
    All,
}

/// One registered experiment and its state, for the experiment listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExperimentListing {
    pub spec: ExperimentSpec,
    pub state: ExperimentListState,
}

impl ExperimentListing {
    /// The share of the experiment's two comparison arms the treatment arm
    /// should hold, which a readout tests the recorded arms against.
    ///
    /// The arms of a splitting experiment only ever hold families drawn while
    /// it was splitting: a family first assigned with the split off records
    /// [`ExperimentArm::Unsplit`] and is in neither arm. So the arms are held
    /// to the split's share in every state, including with the split off,
    /// which is exactly when a family wrongly counted as treatment would
    /// otherwise go untested. Only an experiment that never splits, running on
    /// every family, has no control arm and nothing to test.
    pub fn expected_treatment_share(&self) -> f64 {
        if self.state == ExperimentListState::All && !self.spec.has_comparison_arms() {
            1.0
        } else {
            f64::from(TREATMENT_BUCKET_LIMIT) / 100.0
        }
    }
}

/// Every experiment in `specs`, in registration order, with its state under
/// the flag values `flag` reports.
pub fn list_experiments(specs: &[ExperimentSpec], flag: &dyn Fn(&str) -> bool) -> Vec<ExperimentListing> {
    specs
        .iter()
        .map(|spec| {
            let waiting: Vec<&'static str> = spec
                .requires
                .iter()
                .copied()
                .filter(|required| !flag(required))
                .collect();
            let state = match experiment_state(specs, spec.key, flag) {
                ExperimentState::Off if flag(TOKEN_EXPERIMENTS_FLAG) && flag(spec.key) && !waiting.is_empty() => {
                    ExperimentListState::WaitingOn(waiting)
                }
                ExperimentState::Off => ExperimentListState::Off,
                ExperimentState::Held { holder } => ExperimentListState::Held { holder },
                ExperimentState::Split => ExperimentListState::Split,
                ExperimentState::All => ExperimentListState::All,
            };
            ExperimentListing { spec: *spec, state }
        })
        .collect()
}

/// The arm a family with `bucket` (in `[0, 100)`) is assigned in an
/// experiment in `state`, or `None` when it is not running.
///
/// This is the draw alone. It knows nothing about the family, so a launch
/// resolves its arms through [`resolve_family_arms`], which keeps the arm the
/// family already holds and decides applicability and eligibility first.
pub fn assign_arm(state: ExperimentState, bucket: u8) -> Option<ExperimentArm> {
    match state {
        ExperimentState::Off | ExperimentState::Held { .. } => None,
        ExperimentState::All => Some(ExperimentArm::Treatment),
        ExperimentState::Split if bucket < TREATMENT_BUCKET_LIMIT => Some(ExperimentArm::Treatment),
        ExperimentState::Split => Some(ExperimentArm::Control),
    }
}

/// The arm a family that holds none yet is first assigned in `spec` while it
/// is in `state`, from the family's `bucket` alone.
///
/// A splitting experiment whose split is off treats every family, so there is
/// no control to compare against: the family records [`ExperimentArm::Unsplit`]
/// rather than joining the treatment arm of a comparison it was never drawn
/// in. Counting those families as treatment would make the arms depend on when
/// a family launched, and so on whatever drivers and products were busy then.
/// An experiment that never splits has no comparison arms and keeps recording
/// `treatment`.
fn first_assignment(spec: &ExperimentSpec, state: ExperimentState, bucket: u8) -> Option<ExperimentArm> {
    match state {
        ExperimentState::All if spec.has_comparison_arms() => Some(ExperimentArm::Unsplit),
        _ => assign_arm(state, bucket),
    }
}

/// The arm a family keeps from what is `recorded` for it.
///
/// An arm is assigned once per family, at its first launch under the
/// experiment, and nothing later moves the family. `stopped` says an
/// experiment was withdrawn from one execution; it is not an assignment and
/// says nothing about which arm the family was given, so it is not kept. The
/// work database stores the assignment apart from `stopped` for that reason.
fn kept_arm(recorded: Option<ExperimentArm>) -> Option<ExperimentArm> {
    recorded.filter(|arm| *arm != ExperimentArm::Stopped)
}

/// The arm a family holds in `key` for a decision made away from a launch, or
/// `None` when the experiment is not running.
///
/// `recorded` is the arm the family's launches recorded, which the family
/// keeps; a family that holds none yet gets the arm its first launch would
/// draw from `bucket`. A decision made this way and the arm the family's
/// launches record therefore agree.
fn family_arm(
    specs: &[ExperimentSpec],
    key: &str,
    flag: &dyn Fn(&str) -> bool,
    recorded: Option<ExperimentArm>,
    bucket: u8,
) -> Option<ExperimentArm> {
    let spec = specs.iter().find(|spec| spec.key == key)?;
    let state = experiment_state(specs, key, flag);
    if !state.is_running() {
        return None;
    }
    kept_arm(recorded).or_else(|| first_assignment(spec, state, bucket))
}

/// What a launch knows about its PR family when it resolves the family's arms.
pub(crate) struct FamilyAtLaunch<'a> {
    /// The driver of the family's first launched execution.
    pub(crate) first_driver: &'a str,
    /// The reasoning mode of the family's root (`"standard"`,
    /// `"investigation"`), or `None` when the root has none.
    pub(crate) root_reasoning: Option<&'a str>,
    /// The arm the family was assigned in an experiment, by key, or `None`
    /// when it holds none yet.
    pub(crate) recorded: &'a dyn Fn(&str) -> Option<ExperimentArm>,
    /// Whether the family can run an experiment's treatment at all.
    pub(crate) eligible: &'a dyn Fn(&str) -> bool,
    /// The family's bucket for an experiment key.
    pub(crate) bucket_for_key: &'a dyn Fn(&str) -> u8,
}

/// The arm set one launch of `family` records: an entry for every running
/// experiment in `specs` and none for the rest.
///
/// For each running experiment, in this order:
///
/// 1. A family that already holds an arm keeps it.
/// 2. A family whose first launch ran on a driver outside the experiment's
///    [`ExperimentFocus::applicable_drivers`], or whose root is not standard
///    reasoning when the experiment's [`ExperimentRunPredicate`] enrols only
///    those, records [`ExperimentArm::NotApplicable`].
/// 3. A family that cannot run the treatment records
///    [`ExperimentArm::NotEligible`].
/// 4. Otherwise the arm is drawn from the family's bucket (see
///    [`first_assignment`]).
///
/// Steps 2 and 3 come before the draw and do not look at the bucket, so they
/// remove the same families from both arms. The draw itself reads only the
/// experiment key and the family, never the driver, product or effort.
///
/// Experiments in [`ExperimentLane::CoordinatorContext`] are never recorded
/// here: their treatment changes the coordinator session, not a family, so
/// they resolve through [`resolve_coordinator_arms`] instead.
pub(crate) fn resolve_family_arms(
    specs: &[ExperimentSpec],
    flag: &dyn Fn(&str) -> bool,
    family: &FamilyAtLaunch<'_>,
) -> ExperimentArmSet {
    specs
        .iter()
        .filter(|spec| spec.lane != Some(ExperimentLane::CoordinatorContext))
        .filter_map(|spec| {
            let state = experiment_state(specs, spec.key, flag);
            if !state.is_running() {
                return None;
            }
            let enrols_root = family.root_reasoning == Some("standard")
                || !spec
                    .focus
                    .run_predicate
                    .is_some_and(ExperimentRunPredicate::enrolls_only_standard_reasoning);
            let arm = if let Some(kept) = kept_arm((family.recorded)(spec.key)) {
                kept
            } else if !enrols_root || !spec.focus.applicable_drivers.includes(family.first_driver) {
                ExperimentArm::NotApplicable
            } else if !(family.eligible)(spec.key) {
                ExperimentArm::NotEligible
            } else {
                first_assignment(spec, state, (family.bucket_for_key)(spec.key))?
            };
            Some((spec.key, arm))
        })
        .collect()
}

/// The arm set the coordinator session launches under: an entry for every
/// running experiment in [`ExperimentLane::CoordinatorContext`], and none
/// for any other lane.
///
/// Coordinator experiments are all-or-nothing. There is one coordinator at
/// a time, so there is no family bucket and no control arm: a running
/// experiment is treatment. [`experiment_state`] rejects `splits: true` for
/// this lane, so a split flag cannot produce [`ExperimentState::Split`].
/// Worker-lane experiments resolve for the families a coordinator launches,
/// never for the coordinator. Lane contention only ever sets two experiments
/// of one lane against each other, so resolving the lane's experiments alone
/// gives the same states as resolving the whole registry.
pub fn resolve_coordinator_arms(specs: &[ExperimentSpec], flag: &dyn Fn(&str) -> bool) -> ExperimentArmSet {
    specs
        .iter()
        .filter(|spec| spec.lane == Some(ExperimentLane::CoordinatorContext))
        .filter_map(|spec| {
            let state = experiment_state(specs, spec.key, flag);
            assign_arm(state, 0).map(|arm| (spec.key, arm))
        })
        .collect()
}

/// The arm of each experiment that was running for one execution's first
/// launch. Stored as one text value in the launch record.
///
/// A missing key means the experiment was not running for that launch, never
/// that the execution was control. An empty set means "recorded, and nothing
/// was running".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExperimentArmSet(BTreeMap<String, ExperimentArm>);

impl ExperimentArmSet {
    /// An empty set: recorded, and nothing was running.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `key`'s arm, replacing an earlier one.
    ///
    /// # Panics
    ///
    /// When `key` is not a valid experiment key (see [`is_valid_key`]). Keys
    /// are declared in [`crate::EXPERIMENT_REGISTRY`], so an invalid one is a programming
    /// error; the restriction is what lets [`Self::encode`] write JSON without
    /// escaping.
    pub fn insert(&mut self, key: impl Into<String>, arm: ExperimentArm) {
        let key = key.into();
        assert!(is_valid_key(&key), "invalid experiment key {key:?}");
        self.0.insert(key, arm);
    }

    /// `key`'s arm, or `None` when it was not running.
    pub fn get(&self, key: &str) -> Option<ExperimentArm> {
        self.0.get(key).copied()
    }

    /// Remove `key` from the arm set, returning its prior arm if present.
    pub fn remove(&mut self, key: &str) -> Option<ExperimentArm> {
        self.0.remove(key)
    }

    /// Whether the execution runs `key`'s treatment (see
    /// [`ExperimentArm::is_treated`]). A stopped experiment is not treated:
    /// stopping withdraws the change for later runs.
    pub fn is_treated(&self, key: &str) -> bool {
        self.get(key).is_some_and(ExperimentArm::is_treated)
    }

    /// Number of experiments recorded.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether nothing is recorded.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every recorded experiment in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, ExperimentArm)> {
        self.0.iter().map(|(key, arm)| (key.as_str(), *arm))
    }

    /// Rewrite every key for which `is_running` is false to
    /// [`ExperimentArm::Stopped`], whichever enrolled arm it held.
    ///
    /// Control is rewritten as well as treatment so both arms lose such
    /// executions alike. A key that is already stopped stays stopped, even if
    /// the experiment has been turned back on since: a later start is not
    /// picked up by an execution that has already launched. A retired
    /// (adopted or dropped) experiment's key keeps its recorded arm because
    /// that arm is history, not a stopped experiment:
    /// [`FeatureFlagsStore::stop_experiments_not_running`] treats those keys
    /// as still running. A key recorded as [`ExperimentArm::NotApplicable`]
    /// or [`ExperimentArm::NotEligible`] keeps that value, because the family
    /// was never enrolled in the experiment.
    pub fn stop_where_not_running(&mut self, mut is_running: impl FnMut(&str) -> bool) {
        for (key, arm) in &mut self.0 {
            let never_enrolled = matches!(*arm, ExperimentArm::NotApplicable | ExperimentArm::NotEligible);
            if *arm != ExperimentArm::Stopped && !never_enrolled && !is_running(key) {
                *arm = ExperimentArm::Stopped;
            }
        }
    }

    /// Canonical text: a JSON object from key to an arm value
    /// ([`ExperimentArm::as_str`]), keys sorted, no whitespace. `{}` for the
    /// empty set.
    pub fn encode(&self) -> String {
        let members: Vec<String> = self
            .0
            .iter()
            .map(|(key, arm)| format!("\"{key}\":\"{}\"", arm.as_str()))
            .collect();
        format!("{{{}}}", members.join(","))
    }

    /// Parse [`Self::encode`]'s text. Whitespace and key order are accepted;
    /// anything that is not an object of valid keys and known arms, each key at
    /// most once, is an error.
    pub fn decode(text: &str) -> Result<Self> {
        let mut rest = text
            .trim_start()
            .strip_prefix('{')
            .ok_or_else(|| anyhow::anyhow!("experiment arm set must be a JSON object, got {text:?}"))?
            .trim_start();
        let mut set = Self::new();
        if let Some(after) = rest.strip_prefix('}') {
            return finish(set, after, text);
        }
        loop {
            let (key, after_key) = take_string(rest, text)?;
            let after_colon = after_key
                .trim_start()
                .strip_prefix(':')
                .ok_or_else(|| anyhow::anyhow!("experiment arm set expects ':' after {key:?} in {text:?}"))?
                .trim_start();
            let (value, after_value) = take_string(after_colon, text)?;
            if !is_valid_key(key) {
                bail!("experiment arm set has invalid key {key:?} in {text:?}");
            }
            let Some(arm) = ExperimentArm::parse(value) else {
                bail!("experiment arm set names unknown arm {value:?} for {key:?}");
            };
            if set.0.insert(key.to_owned(), arm).is_some() {
                bail!("experiment arm set names {key:?} twice in {text:?}");
            }
            let after_value = after_value.trim_start();
            if let Some(after) = after_value.strip_prefix('}') {
                return finish(set, after, text);
            }
            rest = after_value
                .strip_prefix(',')
                .ok_or_else(|| anyhow::anyhow!("experiment arm set expects ',' or '}}' in {text:?}"))?
                .trim_start();
        }
    }
}

/// Whether `key` can name an experiment: non-empty lowercase snake case. The
/// restriction keeps the canonical text free of anything JSON would escape.
pub fn is_valid_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Take a `"..."` string with no escapes off the front of `text`.
fn take_string<'a>(text: &'a str, whole: &str) -> Result<(&'a str, &'a str)> {
    let inner = text
        .strip_prefix('"')
        .ok_or_else(|| anyhow::anyhow!("experiment arm set expects a string in {whole:?}"))?;
    let end = inner
        .find('"')
        .ok_or_else(|| anyhow::anyhow!("experiment arm set has an unterminated string in {whole:?}"))?;
    let (string, after) = inner.split_at(end);
    if string.contains(['\\', '\n']) {
        bail!("experiment arm set has an escape in a string in {whole:?}");
    }
    Ok((string, &after[1..]))
}

fn finish(set: ExperimentArmSet, after_object: &str, whole: &str) -> Result<ExperimentArmSet> {
    if !after_object.trim().is_empty() {
        bail!("experiment arm set has text after the object in {whole:?}");
    }
    Ok(set)
}

impl<K: Into<String>> FromIterator<(K, ExperimentArm)> for ExperimentArmSet {
    fn from_iter<I: IntoIterator<Item = (K, ExperimentArm)>>(iter: I) -> Self {
        let mut set = Self::new();
        for (key, arm) in iter {
            set.insert(key, arm);
        }
        set
    }
}

impl FeatureFlagsStore {
    /// What `key` is doing right now, from the live flag values.
    pub fn experiment_state(&self, key: &str) -> ExperimentState {
        experiment_state(self.experiment_specs(), key, &|name| self.is_enabled(name))
    }

    /// Every registered experiment and where it stands right now, from the
    /// live flag values.
    pub fn list_experiments(&self) -> Vec<ExperimentListing> {
        list_experiments(self.experiment_specs(), &|name| self.is_enabled(name))
    }

    /// The arm a family holds in `key` right now, or `None` when `key` is not
    /// running. For a policy decision made away from a launch, such as the
    /// reasoning a revision is minted with, where no arm set is resolved.
    ///
    /// `recorded` is the arm the family's launches recorded for `key`, which
    /// the family keeps for as long as the experiment runs. A family that
    /// holds none yet gets the arm its first launch would draw from `bucket`,
    /// so the decision and the arm the family's launches record agree.
    pub fn family_experiment_arm(
        &self,
        key: &str,
        recorded: Option<ExperimentArm>,
        bucket: u8,
    ) -> Option<ExperimentArm> {
        family_arm(
            self.experiment_specs(),
            key,
            &|name| self.is_enabled(name),
            recorded,
            bucket,
        )
    }

    /// The arm set one launch of a PR family records right now.
    ///
    /// `first_driver` is the driver of the family's first launched execution,
    /// `root_reasoning` its root's reasoning mode, `recorded` the arm the
    /// family was assigned in a key,
    /// `eligible` whether the family can run a key's treatment at all, and
    /// `bucket_for_key` the family's bucket for a key. A family keeps the arm
    /// it already holds; otherwise applicability and eligibility are decided
    /// before the arm is drawn. See [`resolve_family_arms`].
    pub fn resolve_family_experiment_arms(
        &self,
        first_driver: &str,
        root_reasoning: Option<&str>,
        recorded: impl Fn(&str) -> Option<ExperimentArm>,
        eligible: impl Fn(&str) -> bool,
        bucket_for_key: impl Fn(&str) -> u8,
    ) -> ExperimentArmSet {
        resolve_family_arms(
            self.experiment_specs(),
            &|name| self.is_enabled(name),
            &FamilyAtLaunch {
                first_driver,
                root_reasoning,
                recorded: &recorded,
                eligible: &eligible,
                bucket_for_key: &bucket_for_key,
            },
        )
    }

    /// The arm set the coordinator session launches under right now.
    /// Coordinator-lane experiments only; all-or-nothing (treatment or off).
    /// See [`resolve_coordinator_arms`].
    pub fn resolve_coordinator_experiment_arms(&self) -> ExperimentArmSet {
        resolve_coordinator_arms(self.experiment_specs(), &|name| self.is_enabled(name))
    }

    /// Rewrite every key of `arms` whose experiment is not running now to
    /// [`ExperimentArm::Stopped`]. A retired (adopted or dropped) experiment's
    /// key keeps its recorded arm because that arm is history. Restarted keys
    /// become stopped on retry so new launches leave the old comparison. The
    /// dropped instruction-channel terse experiment also stops on retry because
    /// new launches no longer deliver its treatment; completed arms stay intact.
    /// See [`ExperimentArmSet::stop_where_not_running`].
    pub fn stop_experiments_not_running(&self, arms: &mut ExperimentArmSet) {
        arms.stop_where_not_running(|key| {
            retired_experiment(key).is_some_and(|entry| {
                entry.outcome != RetiredExperimentOutcome::Restarted
                    && key != TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT
            }) || self.experiment_state(key).is_running()
        });
    }
}

#[cfg(test)]
mod fresh_family;
#[cfg(test)]
pub(crate) use fresh_family::{resolve_arms, resolve_arms_for_driver, resolve_arms_for_launch};
#[cfg(test)]
mod tests;
