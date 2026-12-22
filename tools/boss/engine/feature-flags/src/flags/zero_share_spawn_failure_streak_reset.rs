use crate::FeatureFlagSpec;

pub const ZERO_SHARE_SPAWN_FAILURE_STREAK_RESET_FLAG: &str = "zero_share_spawn_failure_streak_reset";

pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ZERO_SHARE_SPAWN_FAILURE_STREAK_RESET_FLAG,
    description: "Withdraw current standard pre-start spawn-failure streaks for drivers explicitly \
        switched to zero traffic share when no independently enabled standard dispatch path remains. \
        Historical failure records and detection remain intact. DEFAULT ON. Turn off to preserve \
        pre-start streaks across traffic split edits.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
