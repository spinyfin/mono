// Feature flag `notification_dedup`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 80;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "notification_dedup",
    description: "Run LLM near-duplicate detection when persisting an Attention item \
         (creation path) and on startup (sweep). Off by default — enable to \
         opt in; set to false to kill immediately if it misbehaves.",
    category: "notifications",
    default_enabled: false,
    capability_id: None,
};
