use crate::FeatureFlagSpec;

pub const MERGE_POLLER_SWEEP_FLAG: &str = "merge_poller_sweep";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_POLLER_SWEEP_FLAG,
    description: "Run the merge poller's periodic full sweep and adaptive per-PR GitHub polling. Turn off to stop that background GitHub traffic at runtime (for example while the account is rate limited); requested PR reconciles and merge-queue observation keep running, so merging still works.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
