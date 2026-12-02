// Feature flag `notification_dedup_sensibility`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 100;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "notification_dedup_sensibility",
    description: "Also evaluate whether a candidate Attention is stale or not actionable, \
         and suppress on High confidence. Requires notification_dedup. Off by default.",
    category: "notifications",
    default_enabled: false,
    capability_id: None,
};
