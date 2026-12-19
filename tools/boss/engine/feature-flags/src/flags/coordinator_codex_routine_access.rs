use crate::FeatureFlagSpec;

pub const COORDINATOR_CODEX_ROUTINE_ACCESS_FLAG: &str = "coordinator_codex_routine_access";
pub const RANK: u32 = 462;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CODEX_ROUTINE_ACCESS_FLAG,
    description: "Allow Codex coordinator sessions and their research children workspace/temp writes and network access while retaining on-request consent. Default on. Disable to restore read-only policy on the next fresh or replacement session; existing sessions keep their launch policy.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
