use crate::FeatureFlagSpec;
pub const CUBE_FETCH_COALESCING_FLAG: &str = "cube_fetch_coalescing";
/// Read by cube: `0` makes every cube process fetch on its own again.
pub const CUBE_FETCH_COALESCING_ENV: &str = "CUBE_FETCH_COALESCING";
pub const RANK: u32 = 1043;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CUBE_FETCH_COALESCING_FLAG,
    description: "Let cube processes that fetch the same shared repository at the same time share one fetch started after they asked, instead of each running its own. Disable to make every cube command fetch on its own, as before.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
