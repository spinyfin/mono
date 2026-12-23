use crate::FeatureFlagSpec;

pub const PROMPT_CACHE_CI_WAIT_CAP_FLAG: &str = "prompt_cache_ci_wait_cap";
pub const RANK: u32 = 357;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROMPT_CACHE_CI_WAIT_CAP_FLAG,
    description: "Cap `boss pr checks --wait` so a driver whose prompt cache expires gets a still-running result before retention, and the next model request can refresh the cache. Off waits until the caller timeout or CI settlement, as before.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
