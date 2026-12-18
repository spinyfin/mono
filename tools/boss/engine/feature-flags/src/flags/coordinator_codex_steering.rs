use crate::FeatureFlagSpec;

pub const COORDINATOR_CODEX_STEERING_FLAG: &str = "coordinator_codex_steering";
pub const RANK: u32 = 466;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CODEX_STEERING_FLAG,
    description: "Deliver ordinary chat input to an active Codex coordinator turn after acknowledged insertion. Disable at runtime to queue new input until the current turn finishes; already dispatched input still settles exactly once.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
