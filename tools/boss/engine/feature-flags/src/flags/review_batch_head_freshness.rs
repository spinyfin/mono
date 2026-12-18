use crate::FeatureFlagSpec;

pub const REVIEW_BATCH_HEAD_FRESHNESS_FLAG: &str = "review_batch_head_freshness";
pub const RANK: u32 = 1002;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_BATCH_HEAD_FRESHNESS_FLAG,
    description: "Check the live PR head before starting a review member and supersede unfinished batches on head changes. Cancels stale members and queues current-head admission. Turn off to restore frozen-target dispatch.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
