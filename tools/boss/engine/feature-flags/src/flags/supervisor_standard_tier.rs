use crate::QualificationSource;
use crate::{ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec};

/// Key of the experiment that runs a treated family's review supervisor on the
/// Balanced model tier whatever the batch's review profile.
pub const SUPERVISOR_STANDARD_TIER_EXPERIMENT: &str = "supervisor_standard_tier";

/// Splits [`SUPERVISOR_STANDARD_TIER_EXPERIMENT`] between half of families and all.
pub const SUPERVISOR_STANDARD_TIER_AB_SPLIT_FLAG: &str = "supervisor_standard_tier_ab_split";

pub const RANK: u32 = 400;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SUPERVISOR_STANDARD_TIER_EXPERIMENT,
    description: "Experiment `supervisor_standard_tier` (token-consumption investigation R9; no lane). The consolidating review supervisor of a treated PR family runs on the Balanced model tier (Sonnet on Claude) whatever the batch's review profile; control supervisors keep the profile's tier. First-round reviewers are never changed. Which families are treated is decided by `supervisor_standard_tier_ab_split`, and every launch records its family's arm so the arms can be compared in the Token Usage window by model. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and the next supervisor launch gets the profile's tier; a supervisor already running keeps its model.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    410,
    FeatureFlagSpec {
        name: SUPERVISOR_STANDARD_TIER_AB_SPLIT_FLAG,
        description: "Run `supervisor_standard_tier` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews and guides share one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `supervisor_standard_tier` is off. DEFAULT ON, so switching `supervisor_standard_tier` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 60;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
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
};
