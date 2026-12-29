use crate::FeatureFlagSpec;

pub const RANK: u32 = 1005;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_stop_provenance",
    description: "Record deliberate stale-worker stops durably, block re-adoption during teardown, and recover interrupted stops after restart. Off stops recording new intents; existing intents still resolve safely.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
