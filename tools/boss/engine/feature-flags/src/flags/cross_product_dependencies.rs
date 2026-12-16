use crate::FeatureFlagSpec;

pub const CROSS_PRODUCT_DEPENDENCIES_FLAG: &str = "cross_product_dependencies";
pub const RANK: u32 = 1041;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CROSS_PRODUCT_DEPENDENCIES_FLAG,
    description: "Allow a dependency edge between work items in different products. Turn off to refuse new cross-product edges immediately, without a restart. Edges that already exist stay visible and keep holding their dependents until the prerequisite finishes.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
