use crate::FeatureFlagSpec;

pub const COORDINATOR_CODEX_FLAG: &str = "coordinator_codex";
pub const RANK: u32 = 461;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CODEX_FLAG,
    description: "Allow the optional Codex coordinator through the native chat host. Default off; internal driver selection is also required. Disable and reset to restore Claude.",
    category: "coordinator",
    default_enabled: false,
    capability_id: None,
};
