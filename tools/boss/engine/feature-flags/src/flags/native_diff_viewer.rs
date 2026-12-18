// Runtime rollback for the native macOS diff renderer.

use crate::FeatureFlagSpec;

pub const NATIVE_DIFF_VIEWER_FLAG: &str = "native_diff_viewer";
pub const RANK: u32 = 1031;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: NATIVE_DIFF_VIEWER_FLAG,
    description: "Use the standalone native diff viewer in the navigator Diff tab and PR diff \
         windows. DEFAULT ON. Turn off to immediately restore the legacy renderer in open \
         diff surfaces without restarting the app. SwiftPM builds always use the legacy viewer.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
