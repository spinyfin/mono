// Feature flag `bg_coordinator_conversation_read`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Kill-switch flag gating `GetCoordinatorConversation` (`boss coordinator conversation`).
pub const BG_COORDINATOR_CONVERSATION_READ_FLAG: &str = "bg_coordinator_conversation_read";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 466;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_CONVERSATION_READ_FLAG,
    description: "Allow the unattended background coordinator to read redacted, fenced recent \
         messages from the interactive coordinator chat via `boss coordinator conversation`. \
         Kill switch: set false to immediately refuse `GetCoordinatorConversation` requests \
         without rebuilding the engine.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
