use crate::FeatureFlagSpec;

pub const MERGE_BOUNCE_AUTO_REVIEW_FLAG: &str = "merge_bounce_auto_review";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_BOUNCE_AUTO_REVIEW_FLAG,
    description: "Review the current head automatically when engine fixes supersede merge approval, preserving the merge request. Off restores the previous bounce behavior.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
