use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec, GuardrailSample,
    QualificationSource,
};

/// Key of the CI-watch guard experiment: refuse `gh pr checks --watch` and
/// `gh run watch` for treated Claude Standard workers, because the engine
/// watches CI. No lane; it may overlap any other experiment.
pub const CI_WATCH_GUARD_EXPERIMENT: &str = "ci_watch_guard";

/// Splits [`CI_WATCH_GUARD_EXPERIMENT`] between half of families and all.
pub const CI_WATCH_GUARD_AB_SPLIT_FLAG: &str = "ci_watch_guard_ab_split";

pub const RANK: u32 = 590;
pub const EXPERIMENT_PRIORITY: u32 = 190;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_WATCH_GUARD_EXPERIMENT,
    description: "Experiment `ci_watch_guard` (token-consumption investigation R4 step 2; no lane). Treated \
                 Claude Standard workers have `gh pr checks --watch` and `gh run watch` refused, with a pointer to the \
                 rule that the engine watches CI. The CI-remediation brief kind is exempt, because that brief \
                 instructs `gh pr checks --watch`. Eligible CI-build workers and treated `ci_as_checkleft` runs are exempt for the \
                 same reason, keyed on their recorded application decision. Control launches are unchanged. Which PR \
                 families are treated is decided by `ci_watch_guard_ab_split`. Has no effect while `token_experiments` \
                 is off. DEFAULT OFF: ships inert. Kill switch: set false and the next launch carries no guard; a \
                 worker already running keeps the one it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    600,
    FeatureFlagSpec {
        name: CI_WATCH_GUARD_AB_SPLIT_FLAG,
        description: "Run `ci_watch_guard` as an A/B experiment on half of PR families, chosen by a stable hash of \
                 the PR family and the experiment key. A work item and all of its revisions, reviews and guides share \
                 one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has \
                 no effect while `ci_watch_guard` is off. DEFAULT ON, so switching `ci_watch_guard` on starts the \
                 split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: CI_WATCH_GUARD_EXPERIMENT,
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
};
