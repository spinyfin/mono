// Feature flag `coordinator_accepted_send_cap`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the accepted-send receipt cap and compaction kill switch.
pub const COORDINATOR_ACCEPTED_SEND_CAP_FLAG: &str = "coordinator_accepted_send_cap";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 478;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_ACCEPTED_SEND_CAP_FLAG,
    description: "Cap persisted coordinator send receipts and compact their file when a \
         chat generation is loaded, evicting the oldest receipts of retired generations. \
         DEFAULT ON. Off: keep every receipt and never rewrite the file. Read when a \
         generation is loaded.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
