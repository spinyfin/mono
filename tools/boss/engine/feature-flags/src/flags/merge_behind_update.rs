use crate::FeatureFlagSpec;

pub const MERGE_BEHIND_UPDATE_FLAG: &str = "merge_behind_update";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_BEHIND_UPDATE_FLAG,
    description: "Automatically update clean BEHIND pull requests with a standing merge request, once per head and at most three times per request. Conflicts use the existing revision flow. Disabling pauses behind merges with an explanation.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
