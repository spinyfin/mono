use crate::FeatureFlagSpec;

pub const ROUTE_DRIVER_GROK_FLAG: &str = "route_driver_grok";
pub const RANK: u32 = 2014;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ROUTE_DRIVER_GROK_FLAG,
    description: "Allow Grok as an automatic routing candidate. Off is the owner's switch: Grok is never automatically routed, though an owner pin or an enabled trial can still reach it. Unset is derived from the traffic split until first enable.",
    category: "dispatch",
    default_enabled: false,
    capability_id: None,
};
