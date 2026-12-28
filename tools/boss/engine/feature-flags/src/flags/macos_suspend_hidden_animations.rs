use crate::FeatureFlagSpec;

pub const MACOS_SUSPEND_HIDDEN_ANIMATIONS_FLAG: &str = "macos_suspend_hidden_animations";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MACOS_SUSPEND_HIDDEN_ANIMATIONS_FLAG,
    description: "Stop status animations in retained hidden macOS tabs and panes. Disable to restore hidden status animation immediately.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
pub const RANK: u32 = 1000;
