use crate::FeatureFlagSpec;

pub const GITHUB_API_TRAFFIC_FLAG: &str = "github_api_traffic";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GITHUB_API_TRAFFIC_FLAG,
    description: "Allow the engine to make GitHub API and gh CLI calls. Turn off (or run `bossctl github pause`) to stop all engine-originated GitHub traffic immediately while keeping the engine, macOS app, CLIs, coordinator, and taxonomy CRUD running.",
    category: "github",
    default_enabled: true,
    capability_id: None,
};
