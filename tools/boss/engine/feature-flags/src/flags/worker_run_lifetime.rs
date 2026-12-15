use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_run_lifetime",
    description: "Keep detached worker runs active after spawn and close them at the real worker end. Off restores spawn-time closure for subsequent launches.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
