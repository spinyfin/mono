use crate::FeatureFlagSpec;

pub const ROUTE_DRIVER_AGY_FLAG: &str = "route_driver_agy";
pub const RANK: u32 = 2015;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ROUTE_DRIVER_AGY_FLAG,
    description: "Allow Antigravity as an automatic routing candidate. Off is the owner's switch: Antigravity is never automatically routed, though an owner pin or an enabled trial can still reach it. Unset is derived from the traffic split until first enable.",
    category: "dispatch",
    default_enabled: false,
    capability_id: None,
};
