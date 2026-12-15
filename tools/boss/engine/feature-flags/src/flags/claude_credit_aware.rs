use crate::FeatureFlagSpec;

pub const CLAUDE_CREDIT_AWARE_FLAG: &str = "claude_credit_aware";
pub const RANK: u32 = 1002;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLAUDE_CREDIT_AWARE_FLAG,
    description: "Read Claude extra-usage capacity and allow fresh, explicitly enabled payable credits to cover plan quota and automatic pacing holds. Runtime refusals and manual caps remain binding. Turn off to stop credit reads and restore plan-only routing immediately without restarting.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
