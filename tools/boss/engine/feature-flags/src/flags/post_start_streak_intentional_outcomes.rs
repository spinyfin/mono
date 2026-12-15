use crate::FeatureFlagSpec;

pub const POST_START_STREAK_INTENTIONAL_OUTCOMES_FLAG: &str = "post_start_streak_intentional_outcomes";
pub const RANK: u32 = 469;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: POST_START_STREAK_INTENTIONAL_OUTCOMES_FLAG,
    description: "Exclude structured intentional engine outcomes from post-start driver failure streaks. DEFAULT ON. Turn off to restore prior streak counting immediately; toggling rebuilds durable streak membership.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
