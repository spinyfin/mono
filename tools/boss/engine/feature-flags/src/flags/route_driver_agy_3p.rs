use crate::FeatureFlagSpec;

pub const ROUTE_DRIVER_AGY_3P_FLAG: &str = "route_driver_agy_3p";
pub const RANK: u32 = 2016;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ROUTE_DRIVER_AGY_3P_FLAG,
    description: "Allow Antigravity third-party models as an automatic routing candidate. Off is the owner's switch: it is never automatically routed, though an owner pin or an enabled trial can still reach it. Unset is derived from the traffic split until first enable.",
    category: "dispatch",
    default_enabled: false,
    capability_id: None,
};
