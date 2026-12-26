use crate::FeatureFlagSpec;

pub const ACTIVITY_FEED_FLAG: &str = "activity_feed";
pub const RANK: u32 = 1051;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ACTIVITY_FEED_FLAG,
    description: "Serve the cross-item Activity feed from the task status ledger (`GetActivityFeed` / `boss activity`). DEFAULT ON: kill switch.",
    category: "history",
    default_enabled: true,
    capability_id: None,
};
