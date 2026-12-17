use crate::FeatureFlagSpec;

pub const CODEX_CREDIT_AWARE_FLAG: &str = "codex_credit_aware";
pub const RANK: u32 = 2001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_CREDIT_AWARE_FLAG,
    description: "Allow a fresh, payable ChatGPT credit balance reported by Codex to cover plan quota and automatic pacing holds. Runtime refusals and manual caps remain binding. Turn off to restore plan-only routing immediately without restarting.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
