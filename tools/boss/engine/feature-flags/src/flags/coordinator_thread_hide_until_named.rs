use crate::FeatureFlagSpec;

pub const COORDINATOR_THREAD_HIDE_UNTIL_NAMED_FLAG: &str = "coordinator_thread_hide_until_named";
pub const RANK: u32 = 466;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_THREAD_HIDE_UNTIL_NAMED_FLAG,
    description: "Withhold new coordinator threads carrying a `seed` placeholder title from the pane until the detached naming pass settles them as `utility_refined` or `work_item`. DEFAULT ON. Disable to show `seed` threads immediately with their fallback name.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
