use crate::FeatureFlagSpec;

pub const MERGE_TRANSIENT_RETRY_FLAG: &str = "merge_transient_retry";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_TRANSIENT_RETRY_FLAG,
    description: "Retry temporary GitHub merge failures (rate limits, 5xx, transport errors) with bounded backoff and clear card status instead of immediately refusing or ending the merge request. Turn off to restore immediate refusal/ending without scheduling retries or querying GitHub's rate_limit endpoint.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
