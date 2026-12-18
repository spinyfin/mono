use crate::FeatureFlagSpec;

pub const APPEND_FIX_COMMITS_FLAG: &str = "append_fix_commits";
pub const RANK: u32 = 355;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: APPEND_FIX_COMMITS_FLAG,
    description: "Preserve published PR commits during automatic fixes. Workers append revisions, clean PRs avoid rebasing, and cube requires fast-forward publication unless an unavoidable rewrite is documented. Off restores the previous revision and push workflow.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
