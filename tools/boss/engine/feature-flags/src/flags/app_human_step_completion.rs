use crate::FeatureFlagSpec;

pub const RANK: u32 = 471;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "app_human_step_completion",
    description: "Complete human-driven steps moved to Done by the registered macOS app, recording a default summary. OFF restores the explicit-summary requirement for the app.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
