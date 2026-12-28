// Runtime kill switch for clearing what the coordinator chat shows.

use crate::FeatureFlagSpec;

/// Stable key for the coordinator chat "Clear chat" action.
pub const COORDINATOR_CHAT_CLEAR_FLAG: &str = "coordinator_chat_clear";

/// Debug-pane position: after `coordinator_persistent_history` (462).
pub const RANK: u32 = 463;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CHAT_CLEAR_FLAG,
    description: "Let the Mac and iPhone apps clear what the coordinator chat shows, and hide cleared \
         messages from it. Nothing is deleted and the running session is not touched. DEFAULT ON. Kill switch: \
         set off (`bossctl flags set coordinator_chat_clear off`) to show the whole history again and hide the \
         action; stored clear points are kept and apply again when turned back on.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
