// Feature flag `notification_dedup_taxonomy`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 90;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "notification_dedup_taxonomy",
    description: "Include non-terminal work items (tasks, chores, revisions, projects) \
         in the dedup comparison set. Requires notification_dedup. Off by default.",
    category: "notifications",
    default_enabled: false,
    capability_id: None,
};
