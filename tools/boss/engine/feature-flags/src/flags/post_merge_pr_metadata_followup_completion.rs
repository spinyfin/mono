use crate::FeatureFlagSpec;

/// Stable key for post-merge title/description follow-up completion.
pub const POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG: &str = "post_merge_pr_metadata_followup_completion";

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG,
    description: "When on, a post-merge follow-up whose findings are only about the merged PR's title or description can complete after the engine verifies that published text changed (and that quoted offending text is gone), without a new PR. Mixed follow-ups still require a follow-up PR for code findings. Off restores the previous behaviour: delivered without a PR fails, and a chore no-op is not checked against the origin PR text.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
