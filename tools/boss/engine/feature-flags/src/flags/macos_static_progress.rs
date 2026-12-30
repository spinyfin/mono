use crate::FeatureFlagSpec;

pub const MACOS_STATIC_PROGRESS_FLAG: &str = "macos_static_progress";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MACOS_STATIC_PROGRESS_FLAG,
    description: "Show steady working symbols and indeterminate progress indicators in the macOS app. Disable to restore repeating status animation immediately (Reduce Motion still applies).",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
pub const RANK: u32 = 1000;
