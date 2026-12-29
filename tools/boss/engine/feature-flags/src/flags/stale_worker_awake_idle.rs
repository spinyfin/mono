use crate::FeatureFlagSpec;

pub const RANK: u32 = 1006;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "stale_worker_awake_idle",
    description: "Count only observed awake time for stale-worker idle stops, with fresh pre-stop clock reads and wake grace. Off restores wall-clock idle accounting.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
