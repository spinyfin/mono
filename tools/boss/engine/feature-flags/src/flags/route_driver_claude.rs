use crate::FeatureFlagSpec;

pub const ROUTE_DRIVER_CLAUDE_FLAG: &str = "route_driver_claude";
pub const RANK: u32 = 2012;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ROUTE_DRIVER_CLAUDE_FLAG,
    description: "Allow Claude as an automatic routing candidate. Off is the owner's switch: Claude is never automatically routed, though an owner pin or an enabled trial can still reach it. Unset is derived from the traffic split until first enable.",
    category: "dispatch",
    default_enabled: false,
    capability_id: None,
};
