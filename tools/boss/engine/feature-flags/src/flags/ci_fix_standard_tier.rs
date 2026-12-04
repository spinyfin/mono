use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentRunPredicate, ExperimentSpec,
    FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

/// Key of the experiment that gives a treated family's CI-fix revision, minted
/// with no failure evidence, standard reasoning at `medium` effort.
pub const CI_FIX_STANDARD_TIER_EXPERIMENT: &str = "ci_fix_standard_tier";

/// Splits [`CI_FIX_STANDARD_TIER_EXPERIMENT`] between half of families and all.
pub const CI_FIX_STANDARD_TIER_AB_SPLIT_FLAG: &str = "ci_fix_standard_tier_ab_split";

pub const RANK: u32 = 420;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_FIX_STANDARD_TIER_EXPERIMENT,
    description: "Experiment `ci_fix_standard_tier` (token-consumption investigation R9; no lane). A CI-fix revision minted with no failure evidence (a queue rejection with no failing check attached, pinned to investigation reasoning on the row) launches with standard reasoning at `medium` effort for a treated PR family instead of the investigation tier. A CI-fix revision with a failed check attached is already standard and is not changed. Which families are treated is decided by `ci_fix_standard_tier_ab_split`, and every launch records its family's arm so the arms can be compared in the Token Usage window. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and the next launch (including a retry) gets the revision's investigation tier; a worker already running keeps the model and effort it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    430,
    FeatureFlagSpec {
        name: CI_FIX_STANDARD_TIER_AB_SPLIT_FLAG,
        description: "Run `ci_fix_standard_tier` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews and guides share one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `ci_fix_standard_tier` is off. DEFAULT ON, so switching `ci_fix_standard_tier` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 70;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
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
};
