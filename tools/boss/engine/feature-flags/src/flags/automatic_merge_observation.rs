use crate::FeatureFlagSpec;

pub const AUTOMATIC_MERGE_OBSERVATION_FLAG: &str = "automatic_merge_observation";
pub const RANK: u32 = 1006;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AUTOMATIC_MERGE_OBSERVATION_FLAG,
    description: "Allow the merge poller sweep to run read-only automatic-merge eligibility observations (fetching repository policy and PR diffs) on clean open PRs. Turning this off immediately stops sweep-driven observation GitHub calls without affecting explicit admission or active kill-switch enforcement.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
