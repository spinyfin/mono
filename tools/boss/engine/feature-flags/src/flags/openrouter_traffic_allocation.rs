use crate::FeatureFlagSpec;

pub const RANK: u32 = 2017;
pub const OPENROUTER_TRAFFIC_ALLOCATION_FLAG: &str = "openrouter_traffic_allocation";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENROUTER_TRAFFIC_ALLOCATION_FLAG,
    description: "Allow OpenRouter percentage traffic allocation for small coding tasks and small revisions of implementation tasks. Off excludes OpenRouter without changing saved shares or explicit pins.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
