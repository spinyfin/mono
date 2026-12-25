use crate::FeatureFlagSpec;

/// Gates branch-identity verification when adopting a draft PR from an unused
/// draft intent (poller and merge-press paths). Off restores the previous
/// unconditional adoption behaviour.
pub const DRAFT_PR_ADOPTION_BRANCH_GATE_FLAG: &str = "draft_pr_adoption_branch_gate";

pub const RANK: u32 = 572;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DRAFT_PR_ADOPTION_BRANCH_GATE_FLAG,
    description: "Require a draft PR's head branch to match the requesting run's branch identity before adopting it from an unused draft intent. Off restores unconditional adoption.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
