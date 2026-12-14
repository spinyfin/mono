use crate::FeatureFlagSpec;

pub const COORDINATOR_CODEX_USAGE_FLAG: &str = "coordinator_codex_usage";
pub const RANK: u32 = 462;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CODEX_USAGE_FLAG,
    description: "Capture interactive Codex coordinator usage from isolated generation rollouts. Disable to stop Codex transcript discovery and accounting immediately; stored usage remains available. Does not enable the optional Codex driver.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
