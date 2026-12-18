use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "declared_wait_resume",
    description: "Resume an eligible idle worker at the first existing observation after its declared wait expires, with durable delivery deduplication and non-interrupting retries. DEFAULT ON. Off restores completion-ladder wake-ups and leaves accepted wait durations unchanged.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
