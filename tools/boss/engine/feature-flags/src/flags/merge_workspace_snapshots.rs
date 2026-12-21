use crate::FeatureFlagSpec;

pub const MERGE_WORKSPACE_SNAPSHOTS_FLAG: &str = "merge_workspace_snapshots";
pub const RANK: u32 = 1002;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_WORKSPACE_SNAPSHOTS_FLAG,
    description: "Verify incorporated main from workspace Git objects, expose the real snapshot wait, and hold permanent verification failures for a decision without dropping the merge request. Disable to restore compare-response snapshots and retries.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
