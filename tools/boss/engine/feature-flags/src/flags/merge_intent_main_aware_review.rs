use crate::FeatureFlagSpec;

pub const MERGE_INTENT_MAIN_AWARE_REVIEW_FLAG: &str = "merge_intent_main_aware_review";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_MAIN_AWARE_REVIEW_FLAG,
    description: "Account for main's changes when reviewing conflict repairs. Approved changes already \
        made or superseded by main do not need renewed approval. Disable to restore the original \
        two-patch comparison and review policy.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
