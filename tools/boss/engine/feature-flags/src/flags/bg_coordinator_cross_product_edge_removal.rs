// Feature flag `bg_coordinator_cross_product_edge_removal`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for background removal of edges that cross products.
pub const BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG: &str = "bg_coordinator_cross_product_edge_removal";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 469;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG,
    description: "Let the background coordinator's dependency removal reach an edge whose other end \
         belongs to another product, when one end is the event's item or its pull request chain, for \
         example the wait a cross-product follow-up is created with. Also requires \
         `bg_coordinator_dependency_removal`. DEFAULT ON. Kill switch: set false to refuse every \
         removal that touches another product again \
         (`bossctl flags set bg_coordinator_cross_product_edge_removal off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
