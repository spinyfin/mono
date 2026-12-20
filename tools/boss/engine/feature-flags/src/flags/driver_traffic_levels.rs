use crate::FeatureFlagSpec;

pub const RANK: u32 = 1021;
pub const DRIVER_TRAFFIC_LEVELS_FLAG: &str = "driver_traffic_levels";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DRIVER_TRAFFIC_LEVELS_FLAG,
    description: "Settings Driver Traffic uses Off / A little / Normal / A lot. Off restores percentage steppers without changing the saved split.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
