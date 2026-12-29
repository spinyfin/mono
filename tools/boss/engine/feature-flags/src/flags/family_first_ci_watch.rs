use crate::FeatureFlagSpec;

pub const FAMILY_FIRST_CI_WATCH_FLAG: &str = "family_first_ci_watch";
pub const RANK: u32 = 2015;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FAMILY_FIRST_CI_WATCH_FLAG,
    description: "After a worker publishes the first head of a PR family, subscribe to that PR's shared CI observation so the engine records the head's first terminal required-CI result for the experiment ledger, whether or not a worker is still live or asks for `boss pr checks`. Off records it only from `boss pr checks` and the merge poller, as before.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
