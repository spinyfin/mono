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

use crate::EXPERIMENT_REGISTRY;

use crate::FeatureFlagsStore;

/// Master switch for every experiment. Off resolves every experiment to
/// off at once; the experiments' own flags are left as they were.
pub const TOKEN_EXPERIMENTS_FLAG: &str = "token_experiments";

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

/// Key of the delta re-review experiment: from the second pre-merge review
/// round on, run one Light-tier reviewer with no supervisor and a delta brief.
pub const DELTA_REREVIEW_EXPERIMENT: &str = "delta_rereview";

/// Splits [`DELTA_REREVIEW_EXPERIMENT`] between half of families and all.
pub const DELTA_REREVIEW_AB_SPLIT_FLAG: &str = "delta_rereview_ab_split";

/// Retired first window; preserves the historical Claude-only read filter.
const RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT: &str = "claude_lean_environment";

/// Key of the Claude-only lean-environment restart: launch Claude workers without
/// personal skills/slash commands, inherited MCP servers, unused built-in tools,
/// or the user-level `CLAUDE.md`. No lane; it may overlap any other experiment.
pub const CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT: &str = "claude_lean_environment_v2";

/// Splits [`CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT`] between half of families and all.
pub const CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG: &str = "claude_lean_environment_v2_ab_split";

/// Historical key of the review-guide experiment. Adopted on 2026-12-03 as the
/// unconditional default (one guide when the PR is ready or opened, at `small`
/// effort). The key is never reused; launch records still carry it for
/// historical reads.
pub const REVIEW_GUIDE_WHEN_READY_EXPERIMENT: &str = "review_guide_when_ready";

/// Key of the experiment that runs a treated family's review supervisor on the
/// Balanced model tier whatever the batch's review profile.
pub const SUPERVISOR_STANDARD_TIER_EXPERIMENT: &str = "supervisor_standard_tier";

/// Splits [`SUPERVISOR_STANDARD_TIER_EXPERIMENT`] between half of families and all.
pub const SUPERVISOR_STANDARD_TIER_AB_SPLIT_FLAG: &str = "supervisor_standard_tier_ab_split";

/// Codex Light/Standard pre-merge leaf reviewers use Sol, at unchanged effort.
pub const CODEX_REVIEW_SOL_EXPERIMENT: &str = "codex_review_sol";
/// Splits [`CODEX_REVIEW_SOL_EXPERIMENT`] independently of delta re-review.
pub const CODEX_REVIEW_SOL_AB_SPLIT_FLAG: &str = "codex_review_sol_ab_split";

/// Key of the experiment that gives a treated family's CI-fix revision, minted
/// with no failure evidence, standard reasoning at `medium` effort.
pub const CI_FIX_STANDARD_TIER_EXPERIMENT: &str = "ci_fix_standard_tier";

/// Splits [`CI_FIX_STANDARD_TIER_EXPERIMENT`] between half of families and all.
pub const CI_FIX_STANDARD_TIER_AB_SPLIT_FLAG: &str = "ci_fix_standard_tier_ab_split";

/// Key of the experiment that gives a treated family's CI-fix revision a
/// detailed failure brief (failing jobs, Bazel targets and capped error excerpts) instead of today's short "Fix failing CI: …" context.
pub const CI_FIX_DETAILED_BRIEF_EXPERIMENT: &str = "ci_fix_detailed_brief";

/// Splits [`CI_FIX_DETAILED_BRIEF_EXPERIMENT`] between half of families and all.
pub const CI_FIX_DETAILED_BRIEF_AB_SPLIT_FLAG: &str = "ci_fix_detailed_brief_ab_split";

/// Key of the experiment that routes a treated family's Claude design and
/// investigation runs one step down: `large` effort at `high`, and `small` or
/// `medium` effort on the investigation model instead of the design model.
pub const INVESTIGATION_ROUTING_EXPERIMENT: &str = "investigation_routing";

/// Splits [`INVESTIGATION_ROUTING_EXPERIMENT`] between half of families and all.
pub const INVESTIGATION_ROUTING_AB_SPLIT_FLAG: &str = "investigation_routing_ab_split";

/// Historical key of the slim post-merge review experiment. Adopted on
/// 2026-12-03 as the unconditional default (medium effort, embedded diff without
/// lockfiles, and no recursive post-merge review of review-minted follow-ups).
/// The key is never reused; launch records still carry it for historical reads.
pub const POST_MERGE_REVIEW_SLIM_EXPERIMENT: &str = "post_merge_review_slim";

/// Key of the revision severity bar experiment: a finding in one of the four
/// always-on categories (regression, duplication, deferred scope, agent-isms)
/// mints a revision only at medium severity or above.
pub const REVISION_GATE_BAR_EXPERIMENT: &str = "revision_gate_bar";

/// Splits [`REVISION_GATE_BAR_EXPERIMENT`] between half of families and all.
pub const REVISION_GATE_BAR_AB_SPLIT_FLAG: &str = "revision_gate_bar_ab_split";

/// Key of the re-review minimum-size experiment: a revision push that changes
/// fewer than [`MIN_REVIEW_CHANGED_LINES_TREATMENT`] lines since the last
/// reviewed commit does not trigger a re-review.
pub const MIN_REVIEW_CHANGED_LINES_EXPERIMENT: &str = "min_review_changed_lines";

/// Splits [`MIN_REVIEW_CHANGED_LINES_EXPERIMENT`] between half of families and all.
pub const MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG: &str = "min_review_changed_lines_ab_split";

/// The changed-line floor a treated family's re-review gate uses. A push that
/// changes fewer lines than this since the last reviewed commit is skipped.
/// Fixed for the life of the key: a different floor is a new experiment.
pub const MIN_REVIEW_CHANGED_LINES_TREATMENT: u64 = 10;

/// Key of the blocking-waits experiment: a treated Claude Standard worker
/// starts a command expected to outlast the foreground limit in the background,
/// declares the wait and ends its turn; a treated Codex worker gets a longer
/// background-terminal timeout and a matching poll yield.
pub const BLOCKING_WAITS_EXPERIMENT: &str = "blocking_waits";

/// Splits [`BLOCKING_WAITS_EXPERIMENT`] between half of families and all.
pub const BLOCKING_WAITS_AB_SPLIT_FLAG: &str = "blocking_waits_ab_split";

/// Key of the first terse worker output experiment, which put the directive
/// in the worker prompt body. Retired in favour of
/// [`TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT`]: a placement change is a new
/// key, so runs under the two placements never mix in one report. It holds no
/// lane and has no flags; its recorded arms still read through
/// `boss cost experiment terse_worker_output`.
pub const TERSE_WORKER_OUTPUT_EXPERIMENT: &str = "terse_worker_output";

/// Key of the terse worker output experiment, version two: tell Standard
/// workers not to narrate between tool calls while preserving deliverables and
/// required structured outputs, delivered through each driver's
/// developer/system instruction channel (prompt top only for a driver with no
/// such channel). Shares the `worker_prompt` lane with `blocking_waits`
/// (registered after it).
pub const TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT: &str = "terse_worker_output_instructions";
/// Splits [`TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT`] between half of
/// families and all.
pub const TERSE_WORKER_OUTPUT_INSTRUCTIONS_AB_SPLIT_FLAG: &str = "terse_worker_output_instructions_ab_split";

/// Key of the CI-as-build experiment: a treated Standard worker in a Bazel
/// repository that runs Buildkite CI on its PRs does not run a full local
/// build and test pass before pushing. It pushes, then monitors the PR's CI the
/// way it would a local build, fixes failures in-session and pushes again until
/// CI is green. The same applies to the post-rebase verification of a
/// conflict-resolution run. Shares the `worker_prompt` lane with
/// `blocking_waits` and `terse_worker_output_instructions` (registered after both).
pub const CI_AS_BUILD_EXPERIMENT: &str = "ci_as_build";
/// Splits [`CI_AS_BUILD_EXPERIMENT`] between half of families and all.
pub const CI_AS_BUILD_AB_SPLIT_FLAG: &str = "ci_as_build_ab_split";

/// A surface on which at most one experiment may be assigned at a time.
///
/// Two experiments that rewrite the same instructions, or reshape the same
/// review, cannot be told apart by any amount of careful assignment, because
/// the treated run received both.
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
}

impl ExperimentLane {
    /// Stable name for reports and the operator doc.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkerPrompt => "worker_prompt",
            Self::PreMergeReview => "pre_merge_review",
            Self::PostMergeReview => "post_merge_review",
            Self::CoordinatorContext => "coordinator_context",
        }
    }
}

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
    /// Whether `driver` is inside this experiment's applicable set.
    pub fn includes(self, driver: &str) -> bool {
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExperimentSpec {
    /// Stable key. Names one treatment for the life of the key: changing a
    /// threshold is a new key, and a key is never reused once adopted or
    /// dropped. Also the name of the experiment's own flag.
    pub key: &'static str,
    /// The lane the experiment holds while it runs, or `None` when it may
    /// overlap anything (a launch flag, a tool guard, a model choice for one
    /// role). Independent assignment keeps such experiments apart instead.
    pub lane: Option<ExperimentLane>,
    /// Flags that must be on for the experiment to run, for example
    /// `review_batch_fanout` for an experiment on batched reviews. With one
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

/// Run-level predicate narrowing which runs within an experiment's
/// [`ExperimentFocus::primary_stage`] the treatment actually changes.
///
/// Evaluated at launch against the un-overridden launch inputs (independent of
/// the family's arm) and recorded on each `work_runs` row so both treatment
/// and control runs matching the predicate can be identified at readout time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExperimentRunPredicate {
    /// A CI-fix revision created without a failing check attached (minted with
    /// `ReasoningMode::Investigation`, such as a merge-queue rebounce or a
    /// Trunk eviction with no failure evidence).
    CiFixNoFailingCheck,
}

impl ExperimentRunPredicate {
    /// Human-readable description of the predicate for CLI and app readouts.
    pub fn label(self) -> &'static str {
        match self {
            Self::CiFixNoFailingCheck => "CI-fix revision with no failing check attached",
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

/// Name of the flag that switches `key` between half of families and all.
pub fn ab_split_flag_name(key: &str) -> String {
    format!("{key}_ab_split")
}

/// Registry entry for `key`, if it is currently registered.
pub fn experiment_spec(key: &str) -> Option<ExperimentSpec> {
    EXPERIMENT_REGISTRY.iter().find(|spec| spec.key == key).copied()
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

macro_rules! central_experiments {
    ($(($priority:expr, $spec:expr)),* $(,)?) => {
        pub(crate) const CENTRAL_EXPERIMENTS: &[(u32, ExperimentSpec)] = &[$(($priority, $spec)),*];
        /// Central experiments awaiting migration to per-file declarations.
        /// Explicit priorities determine lane precedence in [`crate::EXPERIMENT_REGISTRY`].
        ///
        /// The routing experiments hold no lane: they change the model or the
        /// reasoning tier of disjoint populations (a review supervisor, a CI-fix
        /// revision with no failure evidence, a Claude design or investigation run,
        /// or a Codex leaf reviewer), so no run can receive two of them and
        /// independent assignment is enough.
        /// CI detailed briefs share the worker-prompt lane.
        pub const EXPERIMENTS: &[ExperimentSpec] = &[$($spec),*];
    };
}

central_experiments! {
    (40, ExperimentSpec {
        key: DELTA_REREVIEW_EXPERIMENT,
        lane: Some(ExperimentLane::PreMergeReview),
        requires: &["review_batch_fanout"],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::MergedFamilies),
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "pre_merge_review",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
    (50, ExperimentSpec {
        key: CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
        lane: None,
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::QualifyingRuns),
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            run_predicate: None,
        },
    }),
    (60, ExperimentSpec {
        key: SUPERVISOR_STANDARD_TIER_EXPERIMENT,
        lane: None,
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "review_supervisor",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
    (65, ExperimentSpec {
        key: CODEX_REVIEW_SOL_EXPERIMENT,
        lane: None,
        requires: &["review_batch_fanout"],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "pre_merge_review",
            // Review providers are independent of the family's author driver.
            // Enrol every family; only eligible Codex members change model.
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
    (70, ExperimentSpec {
        key: CI_FIX_STANDARD_TIER_EXPERIMENT,
        lane: None,
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::Families),
            qualification_source: QualificationSource::ExperimentMatches,
            primary_stage: "ci_fix_revision",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: Some(ExperimentRunPredicate::CiFixNoFailingCheck),
        },
    }),
    (80, ExperimentSpec {
        key: INVESTIGATION_ROUTING_EXPERIMENT,
        lane: None,
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::QualifyingRuns),
            qualification_source: QualificationSource::InvestigationRouting,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::Only(&["claude"]),
            run_predicate: None,
        },
    }),
    (100, ExperimentSpec {
        key: REVISION_GATE_BAR_EXPERIMENT,
        lane: Some(ExperimentLane::PreMergeReview),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::MergedFamilies),
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "review_finding_revision",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
    (110, ExperimentSpec {
        key: MIN_REVIEW_CHANGED_LINES_EXPERIMENT,
        lane: Some(ExperimentLane::PreMergeReview),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::MergedFamilies),
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "pre_merge_review",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
    (120, ExperimentSpec {
        key: BLOCKING_WAITS_EXPERIMENT,
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::Only(&["claude", "codex"]),
            run_predicate: None,
        },
    }),
    (130, ExperimentSpec {
        key: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::Families),
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
    (140, ExperimentSpec {
        key: CI_AS_BUILD_EXPERIMENT,
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::Families),
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
    (150, ExperimentSpec {
        key: CI_FIX_DETAILED_BRIEF_EXPERIMENT,
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: Some(GuardrailSample::Families),
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "ci_fix_revision",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    }),
}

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredExperiment {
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
pub const RETIRED_EXPERIMENTS: &[RetiredExperiment] = &[
    RetiredExperiment {
        key: BATCHED_SEARCH_EXPERIMENT,
        applicable_drivers: ApplicableDrivers::All,
        on: "2026-12-01",
        outcome: RetiredExperimentOutcome::Dropped,
        successor: None,
    },
    RetiredExperiment {
        key: WORKER_AUTOCOMPACT_EXPERIMENT,
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        on: "2026-12-01",
        outcome: RetiredExperimentOutcome::Adopted,
        successor: None,
    },
    RetiredExperiment {
        key: TERSE_WORKER_OUTPUT_EXPERIMENT,
        applicable_drivers: ApplicableDrivers::All,
        on: "2026-12-02",
        outcome: RetiredExperimentOutcome::Restarted,
        successor: Some(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
    },
    RetiredExperiment {
        key: RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        on: "2026-12-03",
        outcome: RetiredExperimentOutcome::Restarted,
        successor: Some(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
    },
    RetiredExperiment {
        key: REVIEW_GUIDE_WHEN_READY_EXPERIMENT,
        applicable_drivers: ApplicableDrivers::All,
        on: "2026-12-03",
        outcome: RetiredExperimentOutcome::Adopted,
        successor: None,
    },
    RetiredExperiment {
        key: POST_MERGE_REVIEW_SLIM_EXPERIMENT,
        applicable_drivers: ApplicableDrivers::All,
        on: "2026-12-03",
        outcome: RetiredExperimentOutcome::Adopted,
        successor: None,
    },
];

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
    /// Switched on, but another experiment in the same lane is also switched
    /// on and has higher priority. Resolves to off.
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
}

impl ExperimentArm {
    /// Stable value in the launch record.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Treatment => "treatment",
            Self::Stopped => "stopped",
            Self::NotApplicable => "not_applicable",
        }
    }

    /// Inverse of [`Self::as_str`].
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "control" => Some(Self::Control),
            "treatment" => Some(Self::Treatment),
            "stopped" => Some(Self::Stopped),
            "not_applicable" => Some(Self::NotApplicable),
            _ => None,
        }
    }
}

fn candidate(spec: &ExperimentSpec, flag: &dyn Fn(&str) -> bool) -> bool {
    flag(TOKEN_EXPERIMENTS_FLAG) && flag(spec.key) && spec.requires.iter().all(|required| flag(required))
}

/// Resolve what `key` is doing from flag values, in `specs`.
///
/// `flag` answers whether a registered flag is on. An unregistered key is
/// [`ExperimentState::Off`]. The lane rule is enforced here: only experiments
/// that would otherwise run compete for a lane, so one held back by a missing
/// required flag does not keep another out of it.
pub fn experiment_state(specs: &[ExperimentSpec], key: &str, flag: &dyn Fn(&str) -> bool) -> ExperimentState {
    let Some(spec) = specs.iter().find(|spec| spec.key == key) else {
        return ExperimentState::Off;
    };
    if !candidate(spec, flag) {
        return ExperimentState::Off;
    }
    if let Some(lane) = spec.lane
        && let Some(holder) = specs
            .iter()
            .find(|other| other.lane == Some(lane) && candidate(other, flag))
        && holder.key != spec.key
    {
        return ExperimentState::Held { holder: holder.key };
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
    /// Switched on, but another experiment holds its lane.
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
pub fn assign_arm(state: ExperimentState, bucket: u8) -> Option<ExperimentArm> {
    match state {
        ExperimentState::Off | ExperimentState::Held { .. } => None,
        ExperimentState::All => Some(ExperimentArm::Treatment),
        ExperimentState::Split if bucket < TREATMENT_BUCKET_LIMIT => Some(ExperimentArm::Treatment),
        ExperimentState::Split => Some(ExperimentArm::Control),
    }
}

/// The arm set a family launches under: an entry for every running experiment
/// in `specs` and none for the rest, without filtering by driver.
///
/// `bucket_for_key` returns the family's bucket for one experiment key. Two
/// keys hash differently, so two experiments' assignments are independent of
/// each other.
pub fn resolve_arms(
    specs: &[ExperimentSpec],
    flag: &dyn Fn(&str) -> bool,
    bucket_for_key: &dyn Fn(&str) -> u8,
) -> ExperimentArmSet {
    resolve_arms_for_driver(specs, None, flag, bucket_for_key)
}

/// The arm set a family whose first launch runs on `driver` launches under: an
/// entry for every running experiment in `specs` and none for the rest.
///
/// When `driver` is `Some(slug)` and a running experiment's
/// [`ExperimentFocus::applicable_drivers`] does not include `slug`, the launch
/// records [`ExperimentArm::NotApplicable`] without drawing an arm from
/// `bucket_for_key`.
pub fn resolve_arms_for_driver(
    specs: &[ExperimentSpec],
    driver: Option<&str>,
    flag: &dyn Fn(&str) -> bool,
    bucket_for_key: &dyn Fn(&str) -> u8,
) -> ExperimentArmSet {
    specs
        .iter()
        .filter_map(|spec| {
            let state = experiment_state(specs, spec.key, flag);
            if !state.is_running() {
                return None;
            }
            if let Some(driver) = driver
                && !spec.focus.applicable_drivers.includes(driver)
            {
                return Some((spec.key, ExperimentArm::NotApplicable));
            }
            let bucket = bucket_for_key(spec.key);
            assign_arm(state, bucket).map(|arm| (spec.key, arm))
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

    /// Whether the execution runs `key`'s treatment. A stopped experiment is
    /// not treated: stopping withdraws the change for later runs.
    pub fn is_treated(&self, key: &str) -> bool {
        self.get(key) == Some(ExperimentArm::Treatment)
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
    /// stays `not_applicable`, because the family was never enrolled in the
    /// experiment.
    pub fn stop_where_not_running(&mut self, mut is_running: impl FnMut(&str) -> bool) {
        for (key, arm) in &mut self.0 {
            if !matches!(*arm, ExperimentArm::Stopped | ExperimentArm::NotApplicable) && !is_running(key) {
                *arm = ExperimentArm::Stopped;
            }
        }
    }

    /// Canonical text: a JSON object from key to `control`, `treatment`,
    /// `stopped` or `not_applicable`, keys sorted, no whitespace. `{}` for the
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
        experiment_state(&EXPERIMENT_REGISTRY, key, &|name| self.is_enabled(name))
    }

    /// Every registered experiment and where it stands right now, from the
    /// live flag values.
    pub fn list_experiments(&self) -> Vec<ExperimentListing> {
        list_experiments(&EXPERIMENT_REGISTRY, &|name| self.is_enabled(name))
    }

    /// Whether a family whose bucket for `key` is `bucket` is treated by `key`
    /// right now, from the live flags. For a policy decision made away from a
    /// launch, such as the reasoning a revision is minted with, where no arm
    /// set is resolved. It reads the same flags and the same bucket a launch
    /// does, so the decision and the arm the family's launches record agree.
    pub fn is_experiment_treated(&self, key: &str, bucket: u8) -> bool {
        assign_arm(self.experiment_state(key), bucket) == Some(ExperimentArm::Treatment)
    }

    /// The arm set a family launches under right now, without filtering by
    /// driver. `bucket_for_key` is the family's bucket for one experiment key.
    pub fn resolve_experiment_arms(&self, bucket_for_key: impl Fn(&str) -> u8) -> ExperimentArmSet {
        resolve_arms(&EXPERIMENT_REGISTRY, &|name| self.is_enabled(name), &bucket_for_key)
    }

    /// The arm set a family whose first launch runs on `driver` launches under
    /// right now. Running experiments whose [`ApplicableDrivers`] exclude
    /// `driver` record [`ExperimentArm::NotApplicable`] instead of drawing an
    /// arm.
    pub fn resolve_experiment_arms_for_driver(
        &self,
        driver: &str,
        bucket_for_key: impl Fn(&str) -> u8,
    ) -> ExperimentArmSet {
        resolve_arms_for_driver(
            &EXPERIMENT_REGISTRY,
            Some(driver),
            &|name| self.is_enabled(name),
            &bucket_for_key,
        )
    }

    /// The arm set the coordinator session launches under right now.
    /// Coordinator-lane experiments only; all-or-nothing (treatment or off).
    /// See [`resolve_coordinator_arms`].
    pub fn resolve_coordinator_experiment_arms(&self) -> ExperimentArmSet {
        resolve_coordinator_arms(&EXPERIMENT_REGISTRY, &|name| self.is_enabled(name))
    }

    /// Rewrite every key of `arms` whose experiment is not running now to
    /// [`ExperimentArm::Stopped`]. A retired (adopted or dropped) experiment's
    /// key keeps its recorded arm because that arm is history. Restarted keys
    /// become stopped on retry so new launches leave the old comparison.
    /// See [`ExperimentArmSet::stop_where_not_running`].
    pub fn stop_experiments_not_running(&self, arms: &mut ExperimentArmSet) {
        arms.stop_where_not_running(|key| {
            retired_experiment(key).is_some_and(|entry| entry.outcome != RetiredExperimentOutcome::Restarted)
                || self.experiment_state(key).is_running()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::REGISTRY;

    const ALPHA: ExperimentSpec = ExperimentSpec {
        key: "alpha",
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const BETA: ExperimentSpec = ExperimentSpec {
        key: "beta",
        lane: Some(ExperimentLane::WorkerPrompt),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const GAMMA: ExperimentSpec = ExperimentSpec {
        key: "gamma",
        lane: Some(ExperimentLane::PreMergeReview),
        requires: &["review_batch_fanout"],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const DELTA: ExperimentSpec = ExperimentSpec {
        key: "delta",
        lane: None,
        requires: &[],
        splits: false,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const SPECS: &[ExperimentSpec] = &[ALPHA, BETA, GAMMA, DELTA];

    fn state(on: &[&str], key: &str) -> ExperimentState {
        experiment_state(SPECS, key, &|name| on.contains(&name))
    }

    fn arms(on: &[&str], bucket: u8) -> ExperimentArmSet {
        resolve_arms(SPECS, &|name| on.contains(&name), &|_| bucket)
    }

    const COORDINATOR_SPEC: ExperimentSpec = ExperimentSpec {
        key: "coord_compact",
        lane: Some(ExperimentLane::CoordinatorContext),
        requires: &[],
        splits: false,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };

    #[test]
    fn a_coordinator_session_records_only_the_coordinator_lane_experiments() {
        let specs = [ALPHA, DELTA, COORDINATOR_SPEC];
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "delta", "coord_compact"];
        let flag = |name: &str| on.contains(&name);
        let resolved = resolve_coordinator_arms(&specs, &flag);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved.get("coord_compact"), Some(ExperimentArm::Treatment));
        // The same registry resolves the worker-side experiments for a family.
        assert_eq!(resolve_arms(&specs, &flag, &|_| 0).len(), 3);
        // With nothing running in the lane the recorded set is empty, not absent.
        let none = resolve_coordinator_arms(&specs, &|name| name == TOKEN_EXPERIMENTS_FLAG);
        assert!(none.is_empty());
        assert_eq!(none.encode(), "{}");
    }

    #[test]
    fn coordinator_lane_experiments_are_always_all_or_nothing_never_split() {
        let split_coord = ExperimentSpec {
            key: "coord_split",
            lane: Some(ExperimentLane::CoordinatorContext),
            requires: &[],
            splits: true,
            focus: ExperimentFocus {
                guardrail: None,
                qualification_source: QualificationSource::PrimaryStage,
                primary_stage: "filed_work",
                applicable_drivers: ApplicableDrivers::All,
                run_predicate: None,
            },
        };
        let specs = [split_coord];
        let on = [TOKEN_EXPERIMENTS_FLAG, "coord_split", "coord_split_ab_split"];
        let flag = |name: &str| on.contains(&name);
        assert_eq!(
            experiment_state(&specs, "coord_split", &flag),
            ExperimentState::All,
            "coordinator experiments cannot A/B split because there is no concurrent control"
        );
        let resolved = resolve_coordinator_arms(&specs, &flag);
        assert_eq!(resolved.get("coord_split"), Some(ExperimentArm::Treatment));
    }

    #[test]
    fn nothing_runs_until_an_experiment_is_switched_on() {
        // Even with the master switch and every split flag on, as their defaults are.
        let defaults = [
            TOKEN_EXPERIMENTS_FLAG,
            "alpha_ab_split",
            "beta_ab_split",
            "gamma_ab_split",
        ];
        for key in ["alpha", "beta", "gamma", "delta"] {
            assert_eq!(state(&defaults, key), ExperimentState::Off, "{key}");
        }
        assert!(arms(&defaults, 0).is_empty());
        assert_eq!(arms(&defaults, 0).encode(), "{}");
    }

    #[test]
    fn a_key_on_with_the_split_on_runs_on_half_of_families() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "alpha_ab_split"];
        assert_eq!(state(&on, "alpha"), ExperimentState::Split);
        for bucket in 0..TREATMENT_BUCKET_LIMIT {
            assert_eq!(
                arms(&on, bucket).get("alpha"),
                Some(ExperimentArm::Treatment),
                "{bucket}"
            );
        }
        for bucket in TREATMENT_BUCKET_LIMIT..100 {
            assert_eq!(arms(&on, bucket).get("alpha"), Some(ExperimentArm::Control), "{bucket}");
        }
    }

    #[test]
    fn the_split_is_exactly_half_of_the_bucket_space() {
        let treated = (0..100u8)
            .filter(|bucket| assign_arm(ExperimentState::Split, *bucket) == Some(ExperimentArm::Treatment))
            .count();
        assert_eq!(treated, 50);
    }

    #[test]
    fn with_the_split_off_every_family_is_treated() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha"];
        assert_eq!(state(&on, "alpha"), ExperimentState::All);
        for bucket in [0, 49, 50, 99] {
            assert_eq!(
                arms(&on, bucket).get("alpha"),
                Some(ExperimentArm::Treatment),
                "{bucket}"
            );
        }
    }

    #[test]
    fn an_experiment_that_does_not_split_treats_every_family_even_with_a_split_flag_on() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "delta", "delta_ab_split"];
        assert_eq!(state(&on, "delta"), ExperimentState::All);
        assert_eq!(arms(&on, 99).get("delta"), Some(ExperimentArm::Treatment));
    }

    #[test]
    fn the_split_flag_alone_changes_nothing() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha_ab_split"];
        assert_eq!(state(&on, "alpha"), ExperimentState::Off);
        assert!(arms(&on, 0).is_empty());
    }

    #[test]
    fn the_master_switch_stops_every_experiment_at_once() {
        let on = ["alpha", "alpha_ab_split", "delta", "review_batch_fanout", "gamma"];
        for key in ["alpha", "gamma", "delta"] {
            assert_eq!(state(&on, key), ExperimentState::Off, "{key}");
        }
        assert!(arms(&on, 0).is_empty());
        let mut with_master = on.to_vec();
        with_master.push(TOKEN_EXPERIMENTS_FLAG);
        assert_eq!(arms(&with_master, 0).len(), 3);
    }

    #[test]
    fn an_experiment_whose_required_flag_is_off_resolves_to_off_and_records_nothing() {
        let without = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split"];
        assert_eq!(state(&without, "gamma"), ExperimentState::Off);
        assert!(arms(&without, 0).is_empty());
        let with = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split", "review_batch_fanout"];
        assert_eq!(state(&with, "gamma"), ExperimentState::Split);
        assert_eq!(arms(&with, 0).get("gamma"), Some(ExperimentArm::Treatment));
    }

    #[test]
    fn the_experiment_registered_first_wins_a_lane_and_the_other_is_held() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "beta"];
        assert_eq!(state(&on, "alpha"), ExperimentState::All);
        assert_eq!(state(&on, "beta"), ExperimentState::Held { holder: "alpha" });
        assert!(!state(&on, "beta").is_running());
        let resolved = arms(&on, 0);
        assert_eq!(resolved.get("alpha"), Some(ExperimentArm::Treatment));
        assert_eq!(resolved.get("beta"), None, "a held experiment records nothing");
    }

    #[test]
    fn a_lane_frees_up_when_its_holder_is_switched_off() {
        assert_eq!(state(&[TOKEN_EXPERIMENTS_FLAG, "beta"], "beta"), ExperimentState::All);
    }

    #[test]
    fn an_experiment_held_back_by_a_required_flag_does_not_hold_its_lane() {
        // ALPHA and GAMMA are in different lanes, so give BETA a requirement
        // to stand in for "registered first but cannot run".
        const NEEDS_FLAG: ExperimentSpec = ExperimentSpec {
            key: "needs_flag",
            lane: Some(ExperimentLane::WorkerPrompt),
            requires: &["other_flag"],
            splits: false,
            focus: ExperimentFocus {
                guardrail: None,
                qualification_source: QualificationSource::PrimaryStage,
                primary_stage: "filed_work",
                applicable_drivers: ApplicableDrivers::All,
                run_predicate: None,
            },
        };
        const LATER: ExperimentSpec = ExperimentSpec {
            key: "later",
            lane: Some(ExperimentLane::WorkerPrompt),
            requires: &[],
            splits: false,
            focus: ExperimentFocus {
                guardrail: None,
                qualification_source: QualificationSource::PrimaryStage,
                primary_stage: "filed_work",
                applicable_drivers: ApplicableDrivers::All,
                run_predicate: None,
            },
        };
        let specs = [NEEDS_FLAG, LATER];
        let on = [TOKEN_EXPERIMENTS_FLAG, "needs_flag", "later"];
        let flag = |name: &str| on.contains(&name);
        assert_eq!(experiment_state(&specs, "later", &flag), ExperimentState::All);
        let with_requirement = |name: &str| on.contains(&name) || name == "other_flag";
        assert_eq!(
            experiment_state(&specs, "later", &with_requirement),
            ExperimentState::Held { holder: "needs_flag" }
        );
    }

    #[test]
    fn experiments_in_different_lanes_and_laneless_ones_overlap() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "gamma", "review_batch_fanout", "delta"];
        let resolved = arms(&on, 0);
        assert_eq!(resolved.len(), 3);
        for key in ["alpha", "gamma", "delta"] {
            assert!(resolved.get(key).is_some(), "{key} runs alongside the others");
        }
    }

    fn listed(on: &[&str], key: &str) -> ExperimentListState {
        list_experiments(SPECS, &|name| on.contains(&name))
            .into_iter()
            .find(|listing| listing.spec.key == key)
            .unwrap_or_else(|| panic!("{key} is listed"))
            .state
    }

    #[test]
    fn the_listing_names_every_experiment_in_registration_order() {
        let listings = list_experiments(SPECS, &|_| false);
        let keys: Vec<_> = listings.iter().map(|listing| listing.spec.key).collect();
        assert_eq!(keys, ["alpha", "beta", "gamma", "delta"]);
        assert_eq!(listings[0].spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert_eq!(listings[2].spec.requires, ["review_batch_fanout"]);
        assert!(!listings[3].spec.splits);
        assert!(listings.iter().all(|listing| listing.state == ExperimentListState::Off));
    }

    #[test]
    fn the_listing_tells_off_split_and_all_apart() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "alpha_ab_split", "delta"];
        assert_eq!(listed(&on, "alpha"), ExperimentListState::Split);
        assert_eq!(listed(&on, "delta"), ExperimentListState::All);
        assert_eq!(listed(&on, "beta"), ExperimentListState::Off);
        // Without the master switch everything is off, whatever its own flag says.
        assert_eq!(listed(&["alpha", "delta"], "alpha"), ExperimentListState::Off);
    }

    #[test]
    fn the_listing_names_the_experiment_holding_a_lane() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "beta"];
        assert_eq!(listed(&on, "alpha"), ExperimentListState::All);
        assert_eq!(listed(&on, "beta"), ExperimentListState::Held { holder: "alpha" });
    }

    #[test]
    fn the_listing_names_the_required_flags_an_experiment_is_waiting_on() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split"];
        assert_eq!(
            listed(&on, "gamma"),
            ExperimentListState::WaitingOn(vec!["review_batch_fanout"])
        );
        let satisfied = [TOKEN_EXPERIMENTS_FLAG, "gamma", "gamma_ab_split", "review_batch_fanout"];
        assert_eq!(listed(&satisfied, "gamma"), ExperimentListState::Split);
        // Switched off, it is not waiting for anything: off is the answer.
        assert_eq!(listed(&[TOKEN_EXPERIMENTS_FLAG], "gamma"), ExperimentListState::Off);
        assert_eq!(listed(&["gamma"], "gamma"), ExperimentListState::Off);
    }

    #[test]
    fn the_store_lists_claude_lean_environment_as_off_then_split() {
        let (_tmp, store) = store();
        let listing = || {
            store
                .list_experiments()
                .into_iter()
                .find(|listing| listing.spec.key == CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT)
                .expect("claude_lean_environment is registered")
        };
        assert_eq!(listing().state, ExperimentListState::Off);
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        assert_eq!(listing().state, ExperimentListState::Split);
    }

    #[test]
    fn an_unregistered_key_is_off() {
        assert_eq!(
            state(&[TOKEN_EXPERIMENTS_FLAG, "nonsense"], "nonsense"),
            ExperimentState::Off
        );
    }

    #[test]
    fn assignment_is_a_pure_function_of_state_and_bucket() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "alpha", "alpha_ab_split"];
        for bucket in 0..100 {
            assert_eq!(arms(&on, bucket), arms(&on, bucket));
        }
        // Each key is asked for its own bucket, so assignments are independent.
        let both = [
            TOKEN_EXPERIMENTS_FLAG,
            "alpha",
            "alpha_ab_split",
            "delta",
            "gamma",
            "gamma_ab_split",
            "review_batch_fanout",
        ];
        let resolved = resolve_arms(SPECS, &|name| both.contains(&name), &|key| {
            if key == "alpha" { 10 } else { 90 }
        });
        assert_eq!(resolved.get("alpha"), Some(ExperimentArm::Treatment));
        assert_eq!(resolved.get("gamma"), Some(ExperimentArm::Control));
    }

    #[test]
    fn the_arm_set_encodes_canonically_and_round_trips() {
        let set: ExperimentArmSet = [
            ("zeta", ExperimentArm::Stopped),
            ("alpha", ExperimentArm::Treatment),
            ("beta", ExperimentArm::Control),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            set.encode(),
            r#"{"alpha":"treatment","beta":"control","zeta":"stopped"}"#
        );
        assert_eq!(ExperimentArmSet::decode(&set.encode()).unwrap(), set);
        assert_eq!(ExperimentArmSet::new().encode(), "{}");
        assert_eq!(ExperimentArmSet::decode("{}").unwrap(), ExperimentArmSet::new());
    }

    #[test]
    fn decoding_accepts_whitespace_and_any_key_order() {
        let decoded = ExperimentArmSet::decode(" { \"b\" : \"control\" , \"a\" : \"treatment\" } ").unwrap();
        assert_eq!(decoded.encode(), r#"{"a":"treatment","b":"control"}"#);
    }

    #[test]
    fn decoding_rejects_text_that_is_not_an_arm_set() {
        for bad in [
            "",
            "null",
            "[]",
            r#"["alpha"]"#,
            r#"{"alpha":1}"#,
            r#"{"alpha":"Treatment"}"#,
            r#"{"alpha":"half"}"#,
            r#"{"alpha":"treatment""#,
            r#"{"alpha":"treatment",}"#,
            r#"{"alpha":"treatment" "beta":"control"}"#,
            r#"{"alpha" "treatment"}"#,
            r#"{"alpha":"treatment","alpha":"control"}"#,
            r#"{"Alpha":"treatment"}"#,
            r#"{"":"treatment"}"#,
            r#"{"al\"pha":"treatment"}"#,
            r#"{} {}"#,
            r#"{"alpha":"treatment"} x"#,
            r#"{alpha:"treatment"}"#,
        ] {
            assert!(ExperimentArmSet::decode(bad).is_err(), "{bad:?} must not decode");
        }
    }

    #[test]
    fn keys_are_lowercase_snake_case() {
        for valid in ["batched_search", "a", "r7_step_2"] {
            assert!(is_valid_key(valid), "{valid}");
        }
        for invalid in ["", "Batched", "batched-search", "batched search", "a\"b", "a\\b", "é"] {
            assert!(!is_valid_key(invalid), "{invalid:?}");
        }
        for spec in EXPERIMENT_REGISTRY.iter() {
            assert!(is_valid_key(spec.key), "{}", spec.key);
        }
    }

    #[test]
    #[should_panic(expected = "invalid experiment key")]
    fn inserting_a_key_that_would_need_escaping_is_a_programming_error() {
        ExperimentArmSet::new().insert("needs\"escaping", ExperimentArm::Control);
    }

    #[test]
    fn every_arm_round_trips_through_its_stored_value() {
        for arm in [ExperimentArm::Control, ExperimentArm::Treatment, ExperimentArm::Stopped] {
            assert_eq!(ExperimentArm::parse(arm.as_str()), Some(arm));
        }
        assert_eq!(ExperimentArm::parse(""), None);
    }

    #[test]
    fn stopping_rewrites_control_and_treatment_alike_and_keeps_stopped() {
        let mut set: ExperimentArmSet = [
            ("alpha", ExperimentArm::Treatment),
            ("beta", ExperimentArm::Control),
            ("gamma", ExperimentArm::Stopped),
            ("delta", ExperimentArm::Treatment),
        ]
        .into_iter()
        .collect();
        // gamma is running again, but it already stopped for this execution.
        set.stop_where_not_running(|key| matches!(key, "gamma" | "delta"));
        assert_eq!(set.get("alpha"), Some(ExperimentArm::Stopped));
        assert_eq!(set.get("beta"), Some(ExperimentArm::Stopped));
        assert_eq!(set.get("gamma"), Some(ExperimentArm::Stopped));
        assert_eq!(set.get("delta"), Some(ExperimentArm::Treatment));
        assert!(!set.is_treated("alpha"), "a stopped experiment is not treated");
    }

    #[test]
    fn a_stored_key_that_is_no_longer_registered_is_stopped() {
        let mut set: ExperimentArmSet = [("retired_experiment", ExperimentArm::Treatment)].into_iter().collect();
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
        store.stop_experiments_not_running(&mut set);
        assert_eq!(set.get("retired_experiment"), Some(ExperimentArm::Stopped));
    }

    #[test]
    fn a_stored_retired_key_keeps_its_arm() {
        let mut set: ExperimentArmSet = [(WORKER_AUTOCOMPACT_EXPERIMENT, ExperimentArm::Control)]
            .into_iter()
            .collect();
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
        store.stop_experiments_not_running(&mut set);
        assert_eq!(set.get(WORKER_AUTOCOMPACT_EXPERIMENT), Some(ExperimentArm::Control));
    }

    #[test]
    fn registry_experiments_have_their_flags_registered_with_the_documented_defaults() {
        let flag = |name: &str| {
            REGISTRY
                .iter()
                .find(|spec| spec.name == name)
                .unwrap_or_else(|| panic!("flag {name} must be registered"))
        };
        let master = flag(TOKEN_EXPERIMENTS_FLAG);
        assert!(master.default_enabled, "the master switch defaults on");
        assert_eq!(master.category, EXPERIMENT_FLAG_CATEGORY);

        let mut expected = vec![TOKEN_EXPERIMENTS_FLAG.to_owned()];
        for spec in EXPERIMENT_REGISTRY.iter() {
            let own = flag(spec.key);
            assert!(!own.default_enabled, "{} ships inert", spec.key);
            assert_eq!(own.category, EXPERIMENT_FLAG_CATEGORY, "{}", spec.key);
            expected.push(spec.key.to_owned());
            if spec.lane == Some(ExperimentLane::CoordinatorContext) {
                assert!(
                    !spec.splits,
                    "coordinator experiment {} must not declare splits: true",
                    spec.key
                );
            }
            if spec.splits {
                let split_name = ab_split_flag_name(spec.key);
                let split = flag(&split_name);
                assert!(split.default_enabled, "{split_name} defaults on");
                assert_eq!(split.category, EXPERIMENT_FLAG_CATEGORY, "{split_name}");
                expected.push(split_name);
            }
            for required in spec.requires {
                flag(required);
            }
        }
        let mut registered: Vec<String> = REGISTRY
            .iter()
            .filter(|spec| spec.category == EXPERIMENT_FLAG_CATEGORY)
            .map(|spec| spec.name.to_owned())
            .collect();
        registered.sort();
        expected.sort();
        assert_eq!(
            registered, expected,
            "every flag in the experiments category belongs to a registered experiment, and the reverse"
        );
    }

    #[test]
    fn registry_experiment_keys_are_unique() {
        let mut keys: Vec<_> = EXPERIMENT_REGISTRY.iter().map(|spec| spec.key).collect();
        keys.sort();
        let before = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), before);
        let mut retired_keys: Vec<_> = RETIRED_EXPERIMENTS.iter().map(|entry| entry.key).collect();
        retired_keys.sort();
        let retired_before = retired_keys.len();
        retired_keys.dedup();
        assert_eq!(retired_keys.len(), retired_before);
        for retired in RETIRED_EXPERIMENTS {
            assert!(
                EXPERIMENT_REGISTRY.iter().all(|spec| spec.key != retired.key),
                "retired key {} must not remain registered",
                retired.key
            );
        }
    }

    #[test]
    fn prompt_placed_terse_worker_output_is_retired_beside_its_instruction_channel_successor() {
        assert!(is_retired_experiment(TERSE_WORKER_OUTPUT_EXPERIMENT));
        assert!(
            !EXPERIMENTS
                .iter()
                .any(|spec| spec.key == TERSE_WORKER_OUTPUT_EXPERIMENT)
        );
        assert!(!is_retired_experiment(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT));
        let retired = retired_experiment(TERSE_WORKER_OUTPUT_EXPERIMENT).expect("retired");
        assert_eq!(retired.successor, Some(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT));
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Restarted);
        for retired in RETIRED_EXPERIMENTS {
            if let Some(successor) = retired.successor {
                assert!(
                    EXPERIMENTS.iter().any(|spec| spec.key == successor),
                    "successor {successor} of {} must be a registered experiment",
                    retired.key
                );
            }
        }
        assert_ne!(
            TERSE_WORKER_OUTPUT_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT
        );
        // Turning the old flag on is inert: it names no registered experiment.
        assert_eq!(
            experiment_state(EXPERIMENTS, TERSE_WORKER_OUTPUT_EXPERIMENT, &|_| true),
            ExperimentState::Off
        );
        // A subsequent launch no longer delivers the retired directive.
        let (_tmp, store) = store();
        let mut recorded: ExperimentArmSet = [(TERSE_WORKER_OUTPUT_EXPERIMENT, ExperimentArm::Treatment)]
            .into_iter()
            .collect();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(
            recorded.get(TERSE_WORKER_OUTPUT_EXPERIMENT),
            Some(ExperimentArm::Stopped)
        );
        assert!(!store.is_experiment_treated(TERSE_WORKER_OUTPUT_EXPERIMENT, 0));
    }

    #[test]
    fn batched_search_is_retired_and_does_not_hold_worker_prompt() {
        assert_eq!(ExperimentLane::WorkerPrompt.as_str(), "worker_prompt");
        let holders: Vec<&str> = EXPERIMENT_REGISTRY
            .iter()
            .filter(|spec| spec.lane == Some(ExperimentLane::WorkerPrompt))
            .map(|spec| spec.key)
            .collect();
        assert_eq!(
            holders,
            [
                BLOCKING_WAITS_EXPERIMENT,
                TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
                CI_AS_BUILD_EXPERIMENT,
                CI_FIX_DETAILED_BRIEF_EXPERIMENT,
                crate::flags::ci_as_checkleft::KEY,
            ]
        );
        assert!(
            !EXPERIMENT_REGISTRY
                .iter()
                .any(|spec| spec.key == BATCHED_SEARCH_EXPERIMENT),
            "batched_search must not remain registered"
        );
        assert!(is_retired_experiment(BATCHED_SEARCH_EXPERIMENT));
        let retired = retired_experiment(BATCHED_SEARCH_EXPERIMENT).expect("retired");
        assert_eq!(retired.on, "2026-12-01");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Dropped);
        assert_eq!(retired.successor, None);
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, BATCHED_SEARCH_EXPERIMENT, &|_| true),
            ExperimentState::Off
        );
        assert!(
            list_experiments(&EXPERIMENT_REGISTRY, &|_| true)
                .iter()
                .all(|listing| listing.spec.key != BATCHED_SEARCH_EXPERIMENT)
        );
    }

    #[test]
    fn blocking_waits_is_a_prompt_lane_split() {
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == BLOCKING_WAITS_EXPERIMENT)
            .expect("blocking_waits is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        assert_eq!(ab_split_flag_name(spec.key), BLOCKING_WAITS_AB_SPLIT_FLAG);
        assert_eq!(spec.focus.primary_stage, "filed_work");
    }

    #[test]
    fn blocking_waits_is_not_held_by_retired_batched_search() {
        let on = [
            TOKEN_EXPERIMENTS_FLAG,
            BATCHED_SEARCH_EXPERIMENT,
            BLOCKING_WAITS_EXPERIMENT,
        ];
        let flag = |name: &str| on.contains(&name);
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, BLOCKING_WAITS_EXPERIMENT, &flag),
            ExperimentState::All
        );
        let split = [TOKEN_EXPERIMENTS_FLAG, BLOCKING_WAITS_EXPERIMENT];
        let flag = |name: &str| split.contains(&name) || name == BLOCKING_WAITS_AB_SPLIT_FLAG;
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, BLOCKING_WAITS_EXPERIMENT, &flag),
            ExperimentState::Split
        );
    }

    #[test]
    fn worker_autocompact_is_retired_as_adopted() {
        assert!(
            EXPERIMENT_REGISTRY
                .iter()
                .all(|spec| spec.key != WORKER_AUTOCOMPACT_EXPERIMENT),
            "worker_autocompact must not remain in the live registry"
        );
        let retired = retired_experiment(WORKER_AUTOCOMPACT_EXPERIMENT).expect("retired");
        assert_eq!(retired.on, "2026-12-01");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Adopted);
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, WORKER_AUTOCOMPACT_EXPERIMENT, &|_| true),
            ExperimentState::Off
        );
        let resolved = resolve_arms(&EXPERIMENT_REGISTRY, &|_| true, &|_| 0);
        assert!(!resolved.is_treated(WORKER_AUTOCOMPACT_EXPERIMENT));
        assert_eq!(resolved.get(WORKER_AUTOCOMPACT_EXPERIMENT), None);
    }

    const COORD_ALPHA: ExperimentSpec = ExperimentSpec {
        key: "coord_alpha",
        lane: Some(ExperimentLane::CoordinatorContext),
        requires: &[],
        splits: false,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const COORD_BETA: ExperimentSpec = ExperimentSpec {
        key: "coord_beta",
        lane: Some(ExperimentLane::CoordinatorContext),
        requires: &[],
        splits: false,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const COORD_SPLIT: ExperimentSpec = ExperimentSpec {
        key: "coord_split",
        lane: Some(ExperimentLane::CoordinatorContext),
        requires: &[],
        splits: true,
        focus: ExperimentFocus {
            guardrail: None,
            qualification_source: QualificationSource::PrimaryStage,
            primary_stage: "filed_work",
            applicable_drivers: ApplicableDrivers::All,
            run_predicate: None,
        },
    };
    const COORD_SPECS: &[ExperimentSpec] = &[COORD_ALPHA, COORD_BETA, ALPHA, DELTA];

    fn coordinator_arms(on: &[&str]) -> ExperimentArmSet {
        resolve_coordinator_arms(COORD_SPECS, &|name| on.contains(&name))
    }

    #[test]
    fn coordinator_lane_experiments_never_split_even_when_splits_is_true() {
        let specs = [COORD_SPLIT];
        let on = [TOKEN_EXPERIMENTS_FLAG, "coord_split", "coord_split_ab_split"];
        let flag = |name: &str| on.contains(&name);
        assert_eq!(experiment_state(&specs, "coord_split", &flag), ExperimentState::All);
        let resolved = resolve_coordinator_arms(&specs, &flag);
        assert_eq!(resolved.get("coord_split"), Some(ExperimentArm::Treatment));
        assert_ne!(resolved.get("coord_split"), Some(ExperimentArm::Control));
    }

    #[test]
    fn resolve_coordinator_arms_is_all_or_nothing_and_omits_other_lanes() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "coord_alpha", "alpha", "delta"];
        let resolved = coordinator_arms(&on);
        assert_eq!(resolved.get("coord_alpha"), Some(ExperimentArm::Treatment));
        assert_eq!(
            resolved.get("alpha"),
            None,
            "worker-lane experiments are not coordinator arms"
        );
        assert_eq!(
            resolved.get("delta"),
            None,
            "laneless experiments are not coordinator arms"
        );
        assert_eq!(resolved.encode(), r#"{"coord_alpha":"treatment"}"#);

        assert!(coordinator_arms(&[TOKEN_EXPERIMENTS_FLAG]).is_empty());
        assert_eq!(coordinator_arms(&[TOKEN_EXPERIMENTS_FLAG]).encode(), "{}");
    }

    #[test]
    fn the_first_coordinator_experiment_wins_the_lane() {
        let on = [TOKEN_EXPERIMENTS_FLAG, "coord_alpha", "coord_beta"];
        assert_eq!(
            experiment_state(COORD_SPECS, "coord_alpha", &|name| on.contains(&name)),
            ExperimentState::All
        );
        assert_eq!(
            experiment_state(COORD_SPECS, "coord_beta", &|name| on.contains(&name)),
            ExperimentState::Held { holder: "coord_alpha" }
        );
        let resolved = coordinator_arms(&on);
        assert_eq!(resolved.get("coord_alpha"), Some(ExperimentArm::Treatment));
        assert_eq!(
            resolved.get("coord_beta"),
            None,
            "a held coordinator experiment records nothing"
        );
    }

    #[test]
    fn the_master_switch_clears_coordinator_arms() {
        let on = ["coord_alpha"];
        assert!(coordinator_arms(&on).is_empty());
    }

    #[test]
    fn coordinator_lane_experiments_do_not_split_in_the_registry() {
        for spec in EXPERIMENT_REGISTRY.iter() {
            if spec.lane == Some(ExperimentLane::CoordinatorContext) {
                assert!(
                    !spec.splits,
                    "{} is a coordinator-lane experiment and cannot split",
                    spec.key
                );
            }
        }
        assert_eq!(ExperimentLane::CoordinatorContext.as_str(), "coordinator_context");
    }

    #[test]
    fn claude_lean_environment_is_a_laneless_split() {
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT)
            .expect("claude_lean_environment is registered");
        assert_eq!(spec.lane, None);
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        assert_eq!(ab_split_flag_name(spec.key), CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG);
    }

    #[test]
    fn claude_lean_environment_runs_alongside_other_experiments() {
        let on = [
            TOKEN_EXPERIMENTS_FLAG,
            SUPERVISOR_STANDARD_TIER_EXPERIMENT,
            CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
        ];
        let flag = |name: &str| on.contains(&name);
        for key in [SUPERVISOR_STANDARD_TIER_EXPERIMENT, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT] {
            assert_eq!(
                experiment_state(&EXPERIMENT_REGISTRY, key, &flag),
                ExperimentState::All,
                "{key}"
            );
        }
        let resolved = resolve_arms(&EXPERIMENT_REGISTRY, &flag, &|_| 0);
        assert!(resolved.is_treated(SUPERVISOR_STANDARD_TIER_EXPERIMENT));
        assert!(resolved.is_treated(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT));
        assert!(!resolved.is_treated(BATCHED_SEARCH_EXPERIMENT));
        assert!(!resolved.is_treated(WORKER_AUTOCOMPACT_EXPERIMENT));
        assert!(!resolved.is_treated(REVIEW_GUIDE_WHEN_READY_EXPERIMENT));
        assert!(!resolved.is_treated(POST_MERGE_REVIEW_SLIM_EXPERIMENT));
    }

    #[test]
    fn review_guide_when_ready_and_post_merge_review_slim_are_retired_as_adopted() {
        for key in [REVIEW_GUIDE_WHEN_READY_EXPERIMENT, POST_MERGE_REVIEW_SLIM_EXPERIMENT] {
            assert!(is_retired_experiment(key), "{key}");
            let retired = retired_experiment(key).expect("retired");
            assert_eq!(retired.on, "2026-12-03", "{key}");
            assert_eq!(retired.outcome, RetiredExperimentOutcome::Adopted, "{key}");
        }
        assert!(
            EXPERIMENT_REGISTRY
                .iter()
                .all(|spec| spec.lane != Some(ExperimentLane::PostMergeReview)),
            "post_merge_review lane must be free after retiring post_merge_review_slim"
        );
    }

    #[test]
    fn the_routing_experiments_hold_no_lane_and_split() {
        for key in [
            SUPERVISOR_STANDARD_TIER_EXPERIMENT,
            CI_FIX_STANDARD_TIER_EXPERIMENT,
            INVESTIGATION_ROUTING_EXPERIMENT,
        ] {
            let spec = EXPERIMENT_REGISTRY.iter().find(|spec| spec.key == key).expect(key);
            assert_eq!(spec.lane, None, "{key}");
            assert!(spec.splits, "{key}");
            assert!(spec.requires.is_empty(), "{key}");
        }
        assert_eq!(
            ab_split_flag_name(SUPERVISOR_STANDARD_TIER_EXPERIMENT),
            SUPERVISOR_STANDARD_TIER_AB_SPLIT_FLAG
        );
        assert_eq!(
            ab_split_flag_name(CI_FIX_STANDARD_TIER_EXPERIMENT),
            CI_FIX_STANDARD_TIER_AB_SPLIT_FLAG
        );
        assert_eq!(
            ab_split_flag_name(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
            CI_FIX_DETAILED_BRIEF_AB_SPLIT_FLAG
        );
        assert_eq!(
            ab_split_flag_name(INVESTIGATION_ROUTING_EXPERIMENT),
            INVESTIGATION_ROUTING_AB_SPLIT_FLAG
        );
    }

    #[test]
    fn the_routing_experiments_run_together_and_stop_independently() {
        let (_tmp, store) = store();
        let keys = [
            SUPERVISOR_STANDARD_TIER_EXPERIMENT,
            CI_FIX_STANDARD_TIER_EXPERIMENT,
            INVESTIGATION_ROUTING_EXPERIMENT,
        ];
        for key in keys {
            assert!(!store.is_experiment_treated(key, 0), "{key} ships inert");
            store.set(key, true).unwrap();
        }
        for key in keys {
            assert_eq!(store.experiment_state(key), ExperimentState::Split, "{key}");
            assert!(store.is_experiment_treated(key, 49), "{key}");
            assert!(!store.is_experiment_treated(key, 50), "{key}");
        }
        store.set(CI_FIX_STANDARD_TIER_EXPERIMENT, false).unwrap();
        assert!(!store.is_experiment_treated(CI_FIX_STANDARD_TIER_EXPERIMENT, 0));
        assert!(store.is_experiment_treated(SUPERVISOR_STANDARD_TIER_EXPERIMENT, 0));
        assert!(store.is_experiment_treated(INVESTIGATION_ROUTING_EXPERIMENT, 0));

        store.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        assert!(store.is_experiment_treated(INVESTIGATION_ROUTING_EXPERIMENT, 99));
        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        for key in keys {
            assert!(
                !store.is_experiment_treated(key, 0),
                "{key} stops with the master switch"
            );
        }
    }

    #[test]
    fn ci_fix_detailed_brief_holds_worker_prompt_lane_and_splits() {
        let spec = EXPERIMENTS
            .iter()
            .find(|spec| spec.key == CI_FIX_DETAILED_BRIEF_EXPERIMENT)
            .expect("ci_fix_detailed_brief is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        let (_tmp, store) = store();
        assert!(!store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 0));
        store.set(CI_FIX_DETAILED_BRIEF_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
            ExperimentState::Split
        );
        assert!(store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 49));
        assert!(!store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 50));
        store.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
            ExperimentState::Held {
                holder: BLOCKING_WAITS_EXPERIMENT
            }
        );
        store.set(CI_FIX_DETAILED_BRIEF_EXPERIMENT, false).unwrap();
        assert!(!store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 0));
    }

    fn store() -> (tempfile::TempDir, FeatureFlagsStore) {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"));
        store.load().unwrap();
        (tmp, store)
    }

    #[test]
    fn the_store_ships_every_experiment_inert() {
        let (_tmp, store) = store();
        assert_eq!(
            store.experiment_state(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            ExperimentState::Off
        );
        assert_eq!(
            store.experiment_state(WORKER_AUTOCOMPACT_EXPERIMENT),
            ExperimentState::Off
        );
        assert_eq!(store.experiment_state(BATCHED_SEARCH_EXPERIMENT), ExperimentState::Off);
        for bucket in [0, 50, 99] {
            assert!(store.resolve_experiment_arms(|_| bucket).is_empty());
        }
    }

    #[test]
    fn the_store_starts_splits_and_stops_claude_lean_environment_from_its_flags() {
        let (_tmp, store) = store();
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 10)
                .get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 90)
                .get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        store.set(CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            ExperimentState::All
        );
        assert!(
            store
                .resolve_experiment_arms(|_| 90)
                .is_treated(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT)
        );

        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert!(store.resolve_experiment_arms(|_| 10).is_empty());
        store.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, false).unwrap();
        assert!(store.resolve_experiment_arms(|_| 10).is_empty());
    }

    #[test]
    fn the_store_resolves_coordinator_arms_from_the_live_flags() {
        let (_tmp, store) = store();
        assert!(
            store.resolve_coordinator_experiment_arms().is_empty(),
            "no coordinator-lane experiment is registered yet"
        );
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        store.set(CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, false).unwrap();
        assert!(
            store.resolve_coordinator_experiment_arms().is_empty(),
            "laneless experiments do not appear on the coordinator arm set"
        );
        assert_eq!(store.resolve_coordinator_experiment_arms().encode(), "{}");
    }

    #[test]
    fn the_store_stops_a_recorded_experiment_that_has_been_turned_off() {
        let (_tmp, store) = store();
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        let mut recorded = store.resolve_experiment_arms(|_| 90);
        assert_eq!(
            recorded.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        // Still running: the record is untouched, whichever arm the family drew.
        let mut still_running = recorded.clone();
        store.stop_experiments_not_running(&mut still_running);
        assert_eq!(still_running, recorded);

        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, false).unwrap();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(
            recorded.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Stopped)
        );
    }

    #[test]
    fn a_retired_recorded_arm_keeps_its_arm() {
        let (_tmp, store) = store();
        let mut recorded: ExperimentArmSet = [(BATCHED_SEARCH_EXPERIMENT, ExperimentArm::Treatment)]
            .into_iter()
            .collect();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(recorded.get(BATCHED_SEARCH_EXPERIMENT), Some(ExperimentArm::Treatment));
        assert!(!store.is_experiment_treated(BATCHED_SEARCH_EXPERIMENT, 0));
    }

    #[test]
    fn delta_rereview_is_registered_in_pre_merge_lane_requiring_fanout() {
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == DELTA_REREVIEW_EXPERIMENT)
            .expect("delta_rereview is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::PreMergeReview));
        assert_eq!(ExperimentLane::PreMergeReview.as_str(), "pre_merge_review");
        assert_eq!(spec.requires, &["review_batch_fanout"]);
        assert!(spec.splits);
        assert_eq!(ab_split_flag_name(spec.key), DELTA_REREVIEW_AB_SPLIT_FLAG);
    }

    #[test]
    fn delta_rereview_ships_inert_requires_fanout_and_splits_from_its_flags() {
        let (_tmp, store) = store();
        assert_eq!(store.experiment_state(DELTA_REREVIEW_EXPERIMENT), ExperimentState::Off);

        // Switching delta_rereview on while review_batch_fanout is off leaves it off.
        store.set(DELTA_REREVIEW_EXPERIMENT, true).unwrap();
        assert_eq!(store.experiment_state(DELTA_REREVIEW_EXPERIMENT), ExperimentState::Off);
        assert!(store.resolve_experiment_arms(|_| 10).is_empty());

        // Turning on its required flag starts the half-and-half split.
        store.set("review_batch_fanout", true).unwrap();
        assert_eq!(
            store.experiment_state(DELTA_REREVIEW_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store.resolve_experiment_arms(|_| 10).get(DELTA_REREVIEW_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store.resolve_experiment_arms(|_| 90).get(DELTA_REREVIEW_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        // Turning the split off treats every family.
        store.set(DELTA_REREVIEW_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(store.experiment_state(DELTA_REREVIEW_EXPERIMENT), ExperimentState::All);
        assert!(
            store
                .resolve_experiment_arms(|_| 90)
                .is_treated(DELTA_REREVIEW_EXPERIMENT)
        );

        // Turning the master switch or experiment flag off stops it.
        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(store.experiment_state(DELTA_REREVIEW_EXPERIMENT), ExperimentState::Off);
        store.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        store.set(DELTA_REREVIEW_EXPERIMENT, false).unwrap();
        assert_eq!(store.experiment_state(DELTA_REREVIEW_EXPERIMENT), ExperimentState::Off);
    }

    #[test]
    fn review_gate_experiments_are_registered_in_pre_merge_lane_after_delta_rereview() {
        let position = |key: &str| EXPERIMENT_REGISTRY.iter().position(|spec| spec.key == key).unwrap();
        assert!(position(DELTA_REREVIEW_EXPERIMENT) < position(REVISION_GATE_BAR_EXPERIMENT));
        assert!(position(REVISION_GATE_BAR_EXPERIMENT) < position(MIN_REVIEW_CHANGED_LINES_EXPERIMENT));
        for key in [REVISION_GATE_BAR_EXPERIMENT, MIN_REVIEW_CHANGED_LINES_EXPERIMENT] {
            let spec = EXPERIMENT_REGISTRY.iter().find(|spec| spec.key == key).unwrap();
            assert_eq!(spec.lane, Some(ExperimentLane::PreMergeReview));
            assert!(spec.requires.is_empty());
            assert!(spec.splits);
        }
        assert_eq!(
            ab_split_flag_name(REVISION_GATE_BAR_EXPERIMENT),
            REVISION_GATE_BAR_AB_SPLIT_FLAG
        );
        assert_eq!(
            ab_split_flag_name(MIN_REVIEW_CHANGED_LINES_EXPERIMENT),
            MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG
        );
        assert_eq!(MIN_REVIEW_CHANGED_LINES_TREATMENT, 10);
    }

    #[test]
    fn review_gate_experiments_ship_inert_and_split_from_their_flags() {
        for key in [REVISION_GATE_BAR_EXPERIMENT, MIN_REVIEW_CHANGED_LINES_EXPERIMENT] {
            let (_tmp, store) = store();
            assert_eq!(store.experiment_state(key), ExperimentState::Off, "{key} ships inert");
            assert!(store.resolve_experiment_arms(|_| 10).get(key).is_none());

            store.set(key, true).unwrap();
            assert_eq!(store.experiment_state(key), ExperimentState::Split);
            assert_eq!(
                store.resolve_experiment_arms(|_| 10).get(key),
                Some(ExperimentArm::Treatment)
            );
            assert_eq!(
                store.resolve_experiment_arms(|_| 90).get(key),
                Some(ExperimentArm::Control)
            );

            store.set(&ab_split_flag_name(key), false).unwrap();
            assert_eq!(store.experiment_state(key), ExperimentState::All);

            store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
            assert_eq!(store.experiment_state(key), ExperimentState::Off);
        }
    }

    #[test]
    fn only_one_pre_merge_review_experiment_runs_at_a_time() {
        let (_tmp, store) = store();
        store.set(MIN_REVIEW_CHANGED_LINES_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(MIN_REVIEW_CHANGED_LINES_EXPERIMENT),
            ExperimentState::Split
        );

        // The severity bar is registered first, so it takes the lane.
        store.set(REVISION_GATE_BAR_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(REVISION_GATE_BAR_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store.experiment_state(MIN_REVIEW_CHANGED_LINES_EXPERIMENT),
            ExperimentState::Held {
                holder: REVISION_GATE_BAR_EXPERIMENT
            }
        );
    }

    #[test]
    fn terse_worker_output_instructions_shares_the_worker_prompt_lane_behind_blocking_waits() {
        let position = |key: &str| EXPERIMENTS.iter().position(|spec| spec.key == key).unwrap();
        assert!(position(BLOCKING_WAITS_EXPERIMENT) < position(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT));
        let spec = EXPERIMENTS
            .iter()
            .find(|spec| spec.key == TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT)
            .expect("terse_worker_output_instructions is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.requires.is_empty());
        assert!(spec.splits);
        assert_eq!(
            ab_split_flag_name(spec.key),
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_AB_SPLIT_FLAG
        );

        let (_tmp, store) = store();
        assert_eq!(
            store.experiment_state(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            ExperimentState::Off
        );

        // blocking_waits is registered before terse_worker_output_instructions, so it holds terse.
        store.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
        store.set(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            ExperimentState::Held {
                holder: BLOCKING_WAITS_EXPERIMENT,
            }
        );
        store.set(BLOCKING_WAITS_EXPERIMENT, false).unwrap();

        // With blocking_waits off, terse_worker_output_instructions runs its 50/50 split.
        assert_eq!(
            store.experiment_state(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 10)
                .get(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 90)
                .get(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        // Turning the split off treats every family.
        store
            .set(TERSE_WORKER_OUTPUT_INSTRUCTIONS_AB_SPLIT_FLAG, false)
            .unwrap();
        assert_eq!(
            store.experiment_state(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            ExperimentState::All
        );
        assert!(
            store
                .resolve_experiment_arms(|_| 90)
                .is_treated(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT)
        );

        // Turning the master switch or experiment flag off stops it.
        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            ExperimentState::Off
        );
        store.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        store.set(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, false).unwrap();
        assert_eq!(
            store.experiment_state(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            ExperimentState::Off
        );
    }

    #[test]
    fn every_registered_experiment_declares_expected_applicable_drivers() {
        let expected: &[(&str, ApplicableDrivers)] = &[
            (DELTA_REREVIEW_EXPERIMENT, ApplicableDrivers::All),
            (CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, ApplicableDrivers::Only(&["claude"])),
            (SUPERVISOR_STANDARD_TIER_EXPERIMENT, ApplicableDrivers::All),
            (CODEX_REVIEW_SOL_EXPERIMENT, ApplicableDrivers::All),
            (CI_FIX_STANDARD_TIER_EXPERIMENT, ApplicableDrivers::All),
            (INVESTIGATION_ROUTING_EXPERIMENT, ApplicableDrivers::Only(&["claude"])),
            (REVISION_GATE_BAR_EXPERIMENT, ApplicableDrivers::All),
            (MIN_REVIEW_CHANGED_LINES_EXPERIMENT, ApplicableDrivers::All),
            (BLOCKING_WAITS_EXPERIMENT, ApplicableDrivers::Only(&["claude", "codex"])),
            (TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ApplicableDrivers::All),
            (CI_AS_BUILD_EXPERIMENT, ApplicableDrivers::All),
            (CI_FIX_DETAILED_BRIEF_EXPERIMENT, ApplicableDrivers::All),
        ];
        assert_eq!(EXPERIMENTS.len(), expected.len());
        let retired_expected = [
            (TERSE_WORKER_OUTPUT_EXPERIMENT, ApplicableDrivers::All),
            (REVIEW_GUIDE_WHEN_READY_EXPERIMENT, ApplicableDrivers::All),
            (POST_MERGE_REVIEW_SLIM_EXPERIMENT, ApplicableDrivers::All),
            (BATCHED_SEARCH_EXPERIMENT, ApplicableDrivers::All),
            (WORKER_AUTOCOMPACT_EXPERIMENT, ApplicableDrivers::Only(&["claude"])),
            (
                RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
                ApplicableDrivers::Only(&["claude"]),
            ),
        ];
        assert_eq!(RETIRED_EXPERIMENTS.len(), retired_expected.len());
        for (key, drivers) in retired_expected {
            assert_eq!(experiment_applicable_drivers(key), drivers, "{key}");
        }
        for (key, drivers) in expected {
            assert_eq!(experiment_applicable_drivers(key), *drivers, "{key}");
        }
        assert_eq!(
            experiment_applicable_drivers("unregistered_key"),
            ApplicableDrivers::All
        );
    }

    #[test]
    fn lean_environment_restart_uses_a_fresh_claude_only_key() {
        let (_tmp, store) = store();
        let old = RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
        assert_eq!(experiment_applicable_drivers(old), ApplicableDrivers::Only(&["claude"]));
        let retired = retired_experiment(old).unwrap();
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Restarted);
        assert_eq!(store.experiment_state(old), ExperimentState::Off);
        assert_ne!(old, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT);
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        for driver in ["codex", "grok", "agy"] {
            let arms = store.resolve_experiment_arms_for_driver(driver, |_| panic!("inapplicable driver drew an arm"));
            assert_eq!(
                arms.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable)
            );
            assert_eq!(arms.get(old), None);
        }
        for (bucket, expected) in [(0, ExperimentArm::Treatment), (99, ExperimentArm::Control)] {
            let arms = store.resolve_experiment_arms_for_driver("claude", |_| bucket);
            assert_eq!(arms.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT), Some(expected));
            assert_eq!(arms.get(old), None);
        }
        let mut retry: ExperimentArmSet = [(old, ExperimentArm::Treatment)].into_iter().collect();
        store.stop_experiments_not_running(&mut retry);
        assert_eq!(retry.get(old), Some(ExperimentArm::Stopped));
        assert_eq!(retry.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT), None);
    }

    #[test]
    fn driver_scoped_resolution_records_not_applicable_without_drawing_an_arm() {
        let (_tmp, store) = store();
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        store.set(SUPERVISOR_STANDARD_TIER_EXPERIMENT, true).unwrap();
        store.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
        // Also test a split-off (All) driver-scoped experiment on an inapplicable driver.
        store.set(INVESTIGATION_ROUTING_EXPERIMENT, true).unwrap();
        store.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();

        let grok_arms = store.resolve_experiment_arms_for_driver("grok", |key| {
            assert_ne!(
                key, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
                "inapplicable driver must not draw a bucket for claude_lean_environment"
            );
            assert_ne!(
                key, INVESTIGATION_ROUTING_EXPERIMENT,
                "inapplicable driver must not draw a bucket for investigation_routing"
            );
            0
        });
        assert_eq!(
            grok_arms.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert!(!grok_arms.is_treated(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT));
        assert_eq!(
            grok_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert!(!grok_arms.is_treated(INVESTIGATION_ROUTING_EXPERIMENT));
        assert_eq!(
            grok_arms.get(SUPERVISOR_STANDARD_TIER_EXPERIMENT),
            Some(ExperimentArm::Treatment),
            "all-driver experiment still enrols grok"
        );
        // Round-trip encode/decode preserves not_applicable.
        let encoded = grok_arms.encode();
        assert_eq!(ExperimentArmSet::decode(&encoded).unwrap(), grok_arms);

        // Claude launches draw treatment/control normally.
        let claude_treated = store.resolve_experiment_arms_for_driver("claude", |_| 10);
        assert_eq!(
            claude_treated.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        let claude_control = store.resolve_experiment_arms_for_driver("claude", |_| 90);
        assert_eq!(
            claude_control.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );
    }

    #[test]
    fn stopping_an_experiment_keeps_not_applicable_instead_of_marking_stopped() {
        let mut arms = ExperimentArmSet::new();
        arms.insert(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, ExperimentArm::NotApplicable);
        arms.insert(BATCHED_SEARCH_EXPERIMENT, ExperimentArm::Treatment);
        arms.stop_where_not_running(|_| false);
        assert_eq!(
            arms.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::NotApplicable),
            "a family that was never applicable must not turn into a stopped family"
        );
        assert_eq!(arms.get(BATCHED_SEARCH_EXPERIMENT), Some(ExperimentArm::Stopped));
    }

    #[test]
    fn ci_as_build_ships_off_and_queues_behind_every_other_worker_prompt_experiment() {
        let position = |key: &str| EXPERIMENTS.iter().position(|spec| spec.key == key).unwrap();
        assert!(position(BLOCKING_WAITS_EXPERIMENT) < position(CI_AS_BUILD_EXPERIMENT));
        assert!(position(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT) < position(CI_AS_BUILD_EXPERIMENT));
        let spec = EXPERIMENTS
            .iter()
            .find(|spec| spec.key == CI_AS_BUILD_EXPERIMENT)
            .expect("ci_as_build is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.requires.is_empty());
        assert!(spec.splits);
        assert_eq!(ab_split_flag_name(spec.key), CI_AS_BUILD_AB_SPLIT_FLAG);

        // Default off: nothing is assigned until the repo owner switches it on.
        let (_tmp, store) = store();
        assert_eq!(store.experiment_state(CI_AS_BUILD_EXPERIMENT), ExperimentState::Off);
        assert!(!store.resolve_experiment_arms(|_| 10).is_treated(CI_AS_BUILD_EXPERIMENT));

        // Alone in the lane it runs its split.
        store.set(CI_AS_BUILD_EXPERIMENT, true).unwrap();
        assert_eq!(store.experiment_state(CI_AS_BUILD_EXPERIMENT), ExperimentState::Split);

        // Each earlier worker-prompt experiment holds the lane against it, and a
        // held experiment resolves to no arm at all.
        for holder in [TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, BLOCKING_WAITS_EXPERIMENT] {
            store.set(holder, true).unwrap();
            assert_eq!(
                store.experiment_state(CI_AS_BUILD_EXPERIMENT),
                ExperimentState::Held { holder }
            );
            assert_eq!(store.resolve_experiment_arms(|_| 10).get(CI_AS_BUILD_EXPERIMENT), None);
        }
        store.set(BLOCKING_WAITS_EXPERIMENT, false).unwrap();
        store.set(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, false).unwrap();

        // The split flag defaults on; turning it off treats every family.
        assert_eq!(
            store.resolve_experiment_arms(|_| 90).get(CI_AS_BUILD_EXPERIMENT),
            Some(ExperimentArm::Control)
        );
        store.set(CI_AS_BUILD_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(store.experiment_state(CI_AS_BUILD_EXPERIMENT), ExperimentState::All);
        store.set(CI_AS_BUILD_EXPERIMENT, false).unwrap();
        assert_eq!(store.experiment_state(CI_AS_BUILD_EXPERIMENT), ExperimentState::Off);
    }

    #[test]
    fn ci_fix_standard_tier_declares_no_failing_check_run_predicate() {
        assert_eq!(
            experiment_run_predicate(CI_FIX_STANDARD_TIER_EXPERIMENT),
            Some(ExperimentRunPredicate::CiFixNoFailingCheck)
        );
        assert_eq!(
            ExperimentRunPredicate::CiFixNoFailingCheck.label(),
            "CI-fix revision with no failing check attached"
        );
        assert_eq!(experiment_run_predicate(DELTA_REREVIEW_EXPERIMENT), None);
        assert_eq!(experiment_run_predicate("unregistered_key"), None);
    }

    #[test]
    fn ci_as_checkleft_ships_off_and_queues_behind_every_earlier_worker_prompt_experiment() {
        let key = crate::flags::ci_as_checkleft::KEY;
        let split_flag = crate::flags::ci_as_checkleft::AB_SPLIT_FLAG;
        let position = |k: &str| EXPERIMENT_REGISTRY.iter().position(|spec| spec.key == k).unwrap();
        for earlier in [
            BLOCKING_WAITS_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            CI_AS_BUILD_EXPERIMENT,
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
        ] {
            assert!(
                position(earlier) < position(key),
                "{earlier} must precede {key} in worker_prompt lane"
            );
        }
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == key)
            .expect("ci_as_checkleft is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.requires.is_empty());
        assert!(spec.splits);
        assert_eq!(ab_split_flag_name(spec.key), split_flag);
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::All);
        assert_eq!(spec.focus.primary_stage, "filed_work");

        // Default off: nothing is assigned until the repo owner switches it on.
        let (_tmp, store) = store();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
        assert!(!store.resolve_experiment_arms(|_| 10).is_treated(key));

        // Alone in the lane it runs its split.
        store.set(key, true).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::Split);

        // Every earlier worker-prompt experiment (including ci_as_build) holds
        // the lane against it so they cannot run simultaneously.
        for holder in [
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
            CI_AS_BUILD_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            BLOCKING_WAITS_EXPERIMENT,
        ] {
            store.set(holder, true).unwrap();
            assert_eq!(store.experiment_state(key), ExperimentState::Held { holder });
            assert_eq!(store.resolve_experiment_arms(|_| 10).get(key), None);
        }
        for holder in [
            BLOCKING_WAITS_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            CI_AS_BUILD_EXPERIMENT,
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
        ] {
            store.set(holder, false).unwrap();
        }

        // The split flag defaults on; turning it off treats every family.
        assert_eq!(
            store.resolve_experiment_arms(|_| 10).get(key),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store.resolve_experiment_arms(|_| 90).get(key),
            Some(ExperimentArm::Control)
        );
        store.set(split_flag, false).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::All);
        assert_eq!(
            store.resolve_experiment_arms(|_| 90).get(key),
            Some(ExperimentArm::Treatment)
        );
        store.set(key, false).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
    }
}
