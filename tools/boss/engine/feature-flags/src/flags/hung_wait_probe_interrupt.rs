use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "hung_wait_probe_interrupt",
    description: "Interrupt hung workers whose driver rejects mid-turn input to deliver the wait question. Off restores non-interrupting delivery at a later boundary.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
