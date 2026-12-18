use crate::FeatureFlagSpec;

pub const USAGE_CREDIT_REFUSAL_RECOVERY_FLAG: &str = "usage_credit_refusal_recovery";
pub const RANK: u32 = 1004;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: USAGE_CREDIT_REFUSAL_RECOVERY_FLAG,
    description: "Allow fresh payable usage credits to release Claude and Codex quota refusals from before credits were available. Refusals on credits, billing failures and authentication failures remain binding. Turn off to restore all previous refusal holds immediately.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
