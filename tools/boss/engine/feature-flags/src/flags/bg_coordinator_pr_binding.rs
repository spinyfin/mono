use crate::FeatureFlagSpec;

pub const RANK: u32 = 467;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "bg_coordinator_pr_binding",
    description: "Allow audited background coordinator recovery of a missing PR link only for an open PR in the item repository on its own boss/<execution id> branch. DEFAULT ON. Disable to require owner intervention.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
