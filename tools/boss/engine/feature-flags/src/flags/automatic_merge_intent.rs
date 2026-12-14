use crate::FeatureFlagSpec;

pub const AUTOMATIC_MERGE_INTENT_FLAG: &str = "automatic_merge_intent";
pub const RANK: u32 = 1005;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AUTOMATIC_MERGE_INTENT_FLAG,
    description: "Allow the engine to admit and submit automatic-origin merge intents for low-risk PRs that pass repository policy and deterministic engine gates. Turning this off immediately stops new automatic submissions, invalidates active automatic merge authorizations, queues backend cancellation, and leaves human merge requests untouched.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
