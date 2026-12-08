use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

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

pub const RANK: u32 = 530;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_AS_BUILD_EXPERIMENT,
    description: "Experiment `ci_as_build` (lane `worker_prompt`, held while `blocking_waits` or \
             `terse_worker_output_instructions` is splitting). Treated Standard workers in a Bazel repository that runs Buildkite CI on its \
             PRs do not run a full local build and test pass before pushing: they push, then monitor the PR's CI the \
             way they would a local build, waiting for it in the same run, fixing failures in-session and pushing \
             again until CI is green. Conflict-resolution runs do the same in place of re-running builds and tests \
             after a rebase. Building or testing individual targets while developing, the pre-push lint gate and the \
             rules for what counts as done are unchanged. Which PR families are treated is decided by \
             `ci_as_build_ab_split`, and every launch records its family's arm in the execution's launch record so \
             the arms can be compared in `boss cost experiment`, including start-to-ready time. Has no effect while \
             `token_experiments` is off, and is held back while an earlier-registered experiment in the \
             `worker_prompt` lane (`blocking_waits`, `terse_worker_output_instructions`) is splitting. DEFAULT OFF: ships inert. Kill \
             switch: set false and the next launch gets today's prompt; a worker already running keeps the one it \
             started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    540,
    FeatureFlagSpec {
        name: CI_AS_BUILD_AB_SPLIT_FLAG,
        description: "Run `ci_as_build` as an A/B experiment on half of PR families, chosen by a stable hash of the \
             PR family and the experiment key. A work item and all of its revisions, reviews and guides share one \
             arm. On: half of families are treated and the rest are control. Off: every family is treated. Has no \
             effect while `ci_as_build` is off. DEFAULT ON, so switching `ci_as_build` on starts the split; turn \
             this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 140;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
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
};
