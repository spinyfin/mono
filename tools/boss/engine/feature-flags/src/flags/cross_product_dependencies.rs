// Runtime kill switch for cross-product work-item dependency edges
// (`cross_product_dependencies`).

use crate::FeatureFlagSpec;

/// Stable key for allowing `blocks` dependency edges between work items in
/// different products.
pub const CROSS_PRODUCT_DEPENDENCIES_FLAG: &str = "cross_product_dependencies";

/// Debug-pane position: lower sorts first, ties break by name.
pub const RANK: u32 = 1032;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CROSS_PRODUCT_DEPENDENCIES_FLAG,
    description: "Allow dependency edges between work items in different products. DEFAULT ON. \
         Kill switch: set off (`bossctl flags set cross_product_dependencies off`) to restore \
         the single-product dependency edge refusal immediately without restarting the engine.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
