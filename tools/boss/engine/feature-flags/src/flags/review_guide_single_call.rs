use crate::QualificationSource;
use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec, GuardrailSample,
};

/// Key of the experiment that writes a treated family's review guide with one
/// direct utility-model call fed by the captured source packet, instead of an
/// agent session. No lane; it composes with the adopted once-per-PR guide.
pub const REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT: &str = "review_guide_single_call";

/// Splits [`REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT`] between half of families and all.
pub const REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG: &str = "review_guide_single_call_ab_split";

pub const RANK: u32 = 391;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT,
    description: "Experiment `review_guide_single_call` (token-consumption investigation R6, longer-term step; no lane). For a treated PR family the review guide is written by one direct utility-model call fed by the captured source packet, instead of an agent session, and the reply goes through the same guide validation. The call cannot explore the repository, so it links only to lines the prompt shows it. A call that fails or returns an invalid guide fails the attempt exactly as an agent run would, and Retry runs it again. Which families are treated is decided by `review_guide_single_call_ab_split`. Has no effect while `token_experiments` is off. Token use of the call is recorded on the guide attempt (not in the Token Usage window). DEFAULT OFF: ships inert. Kill switch: set false and the next guide launch uses an agent session; a call already in flight finishes.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    392,
    FeatureFlagSpec {
        name: REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG,
        description: "Run `review_guide_single_call` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `review_guide_single_call` is off. DEFAULT ON, so switching `review_guide_single_call` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 35;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT,
    lane: None,
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "review_guide",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
