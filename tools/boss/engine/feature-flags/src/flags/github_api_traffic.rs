use crate::FeatureFlagSpec;

pub const GITHUB_API_TRAFFIC_FLAG: &str = "github_api_traffic";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GITHUB_API_TRAFFIC_FLAG,
    description: "Reserved for gating engine-originated GitHub API and gh CLI calls. Not yet wired: this flag currently has no effect; the transport gate and bossctl pause control are added in #4824.",
    category: "github",
    default_enabled: true,
    capability_id: None,
};
