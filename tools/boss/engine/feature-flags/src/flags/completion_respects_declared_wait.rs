use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "completion_respects_declared_wait",
    description: "Hold automatic PR completion at Stop boundaries and periodic PR rechecks while a worker has an active declared wait. Explicit done proposals still complete the run. Off restores PR inference during declared waits.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
