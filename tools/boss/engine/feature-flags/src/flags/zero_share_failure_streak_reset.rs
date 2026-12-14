use crate::FeatureFlagSpec;

pub const ZERO_SHARE_FAILURE_STREAK_RESET_FLAG: &str = "zero_share_failure_streak_reset";

pub const RANK: u32 = 469;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ZERO_SHARE_FAILURE_STREAK_RESET_FLAG,
    description: "End current post-start failure streaks for all worker kinds of drivers set to \
        zero traffic share when saving the dispatch split. Historical failure records remain intact. \
        DEFAULT ON. Turn off to preserve current streaks across traffic split edits.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
