use crate::FeatureFlagSpec;

pub const MACOS_EXPLICIT_SHADOW_PATHS_FLAG: &str = "macos_explicit_shadow_paths";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MACOS_EXPLICIT_SHADOW_PATHS_FLAG,
    description: "Draw macOS card and floating-control shadows from fixed rounded paths. Disable to restore content-derived shadows immediately.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
pub const RANK: u32 = 1000;
