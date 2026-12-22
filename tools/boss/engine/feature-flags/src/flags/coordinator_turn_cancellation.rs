use crate::FeatureFlagSpec;

pub const COORDINATOR_TURN_CANCELLATION_FLAG: &str = "coordinator_turn_cancellation";
pub const RANK: u32 = 476;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_TURN_CANCELLATION_FLAG,
    description: "Scope replayed coordinator Stop requests to their original turn and log content-free cancellation provenance. Disable to restore unscoped cancellation replay and previous logging.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
