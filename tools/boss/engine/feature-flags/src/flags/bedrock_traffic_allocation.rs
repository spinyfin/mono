use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const BEDROCK_TRAFFIC_ALLOCATION_FLAG: &str = "bedrock_traffic_allocation";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_TRAFFIC_ALLOCATION_FLAG,
    description: "Allow Bedrock percentage traffic allocation. Off excludes Bedrock without changing saved shares or explicit pins.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
