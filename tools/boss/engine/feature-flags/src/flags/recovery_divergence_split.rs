// Feature flag `recovery_divergence_split`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 112;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "recovery_divergence_split",
    description: "When run recovery restages preserved work that amends an already-pushed commit, \
         separate the two first: restage the amendment on top of the pushed commit under a fresh \
         change id, or drop it when it holds nothing new, so the restored history has no divergent \
         change. Enabled by default. Set to false to restage preserved commits exactly as they are.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
