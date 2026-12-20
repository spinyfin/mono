// Runtime rollback for move highlighting in the native macOS diff viewer.

use crate::FeatureFlagSpec;

pub const NATIVE_DIFF_MOVES_FLAG: &str = "native_diff_moves";
pub const RANK: u32 = 1044;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: NATIVE_DIFF_MOVES_FLAG,
    description: "Show moved code as moves in the native diff viewer. DEFAULT ON. Turn off \
         to restore ordinary added and removed styling in open diffs without reopening them.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
