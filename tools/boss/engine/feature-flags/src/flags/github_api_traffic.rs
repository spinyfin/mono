use crate::FeatureFlagSpec;

pub const GITHUB_API_TRAFFIC_FLAG: &str = "github_api_traffic";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GITHUB_API_TRAFFIC_FLAG,
    description: "Allows engine-originated GitHub API and gh CLI traffic. Not yet connected to the engine's traffic gate: toggling it currently has no effect.",
    category: "github",
    default_enabled: true,
    capability_id: None,
};
