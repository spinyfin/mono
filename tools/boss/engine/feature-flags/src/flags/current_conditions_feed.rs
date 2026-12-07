// Kill switch for the live engine current-conditions feed (`bossctl conditions`,
// `GetConditions`, and `EngineHealthReport.conditions`).

use crate::FeatureFlagSpec;

/// Feature flag name gating the live engine current-conditions feed.
pub const CURRENT_CONDITIONS_FEED_FLAG: &str = "current_conditions_feed";

pub const RANK: u32 = 468;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CURRENT_CONDITIONS_FEED_FLAG,
    description: "Aggregate live engine-known operational conditions (driver quota exhaustion \
        and near-limit windows, driver credential failures, pre-start spawn-failure streaks, \
        infrastructure-classified CI failures, and host disk headroom alerts) into `GetConditions`, \
        `bossctl conditions`, and the Engine state pane. DEFAULT ON. Kill switch: set off \
        (`bossctl flags set current_conditions_feed off`) to disable condition aggregation and \
        return an empty list immediately without restarting the engine.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
