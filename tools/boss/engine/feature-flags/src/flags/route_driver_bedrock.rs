use crate::FeatureFlagSpec;

pub const ROUTE_DRIVER_BEDROCK_FLAG: &str = "route_driver_bedrock";
pub const RANK: u32 = 2018;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ROUTE_DRIVER_BEDROCK_FLAG,
    description: "Allow Bedrock as an automatic routing candidate. Off is the owner's switch: Bedrock is never automatically routed, though an owner pin or an enabled trial can still reach it. Unset is derived from the traffic split and bedrock_traffic_allocation until first enable.",
    category: "dispatch",
    default_enabled: false,
    capability_id: None,
};
