use crate::FeatureFlagSpec;

pub const PR_CHECKS_WORKSPACE_HEAD_FLAG: &str = "pr_checks_workspace_head";
pub const RANK: u32 = 356;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PR_CHECKS_WORKSPACE_HEAD_FLAG,
    description: "Let `boss pr checks` use the pushed head of the worker's checkout when the engine has not observed a publication for its PR (a driver that does not report command output, or an engine restart). Off answers \"the latest pushed PR head is unknown\" in that case, as before.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
