use crate::FeatureFlagSpec;

/// Gates carrying an unpublished engine-owned draft PR's delivery forward when
/// the engine itself moves the PR head during a mechanical conflict rebase.
pub const DRAFT_PR_ENGINE_REBASE_CARRY_FORWARD_FLAG: &str = "draft_pr_engine_rebase_carry_forward";

pub const RANK: u32 = 573;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DRAFT_PR_ENGINE_REBASE_CARRY_FORWARD_FLAG,
    description: "Carry an unpublished engine-owned draft PR's delivery forward to the head pushed by an engine mechanical conflict rebase. Off leaves delivered_head unchanged after engine rebases.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
