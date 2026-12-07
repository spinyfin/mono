// Kill switch for background coordinator read-only access to the interactive
// coordinator's recent conversation via `boss coordinator conversation`.

use crate::FeatureFlagSpec;

/// Stable key for the background coordinator conversation read kill switch.
pub const BG_COORDINATOR_CONVERSATION_READ_FLAG: &str = "bg_coordinator_conversation_read";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 466;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_CONVERSATION_READ_FLAG,
    description: "Allow the unattended background coordinator to read redacted, fenced recent \
         messages from the interactive coordinator's native chat transcript via \
         `boss coordinator conversation` before escalating to the human. DEFAULT ON. \
         Kill switch: set false to immediately refuse `GetCoordinatorConversation` RPCs \
         without restarting the engine.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
