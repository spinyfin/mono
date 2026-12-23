// Kill switch for dated parks.
use crate::FeatureFlagSpec;

pub const PARK_UNTIL_WAKE_FLAG: &str = "park_until_wake";
pub const RANK: u32 = 2010;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PARK_UNTIL_WAKE_FLAG,
    description: "Parking an item until a date and time, and waking it then. DEFAULT ON. OFF refuses new and changed dates and wakes nothing: items with a date stay parked and can still be started, or have the date removed, by hand. Turning it back ON wakes any that came due, within 30 seconds.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
