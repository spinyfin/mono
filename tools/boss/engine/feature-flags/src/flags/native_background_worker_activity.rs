use crate::FeatureFlagSpec;

pub const RANK: u32 = 1007;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "native_background_worker_activity",
    description: "Reserve Needs input for blocking prompts and open questions; show native background commands as waiting on work and empty finished turns as idle. Off restores the declared-wait-only classifier and nudge behavior.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
