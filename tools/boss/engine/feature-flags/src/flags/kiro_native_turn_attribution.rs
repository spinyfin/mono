use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "kiro_native_turn_attribution",
    description: "Treat a Kiro pane as settled when every Boss-admitted prompt has its native turn, ignoring turns Kiro starts itself for background-job notifications and blank user records left by a cancelled turn. Off restores the raw turn-count check, which can block all engine input after either shape appears.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
