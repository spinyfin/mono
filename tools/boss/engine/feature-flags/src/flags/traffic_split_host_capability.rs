use crate::FeatureFlagSpec;

pub const TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG: &str = "traffic_split_host_capability";
pub const RANK: u32 = 1034;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG,
    description: "Skip a traffic-split driver that no enabled host can run and renormalise \
         among the remaining funded drivers. DEFAULT ON. Kill switch: set false to restore \
         picking an unhosted driver and burning pre-start attempts. Explicit pins, pool \
         routing, and a sole capability-eligible driver still fail at placement.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
