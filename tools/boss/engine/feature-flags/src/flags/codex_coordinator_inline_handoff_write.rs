// Feature flag `codex_coordinator_inline_handoff_write`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Kill switch for the inline handoff write form named to a Codex coordinator.
pub const CODEX_COORDINATOR_INLINE_HANDOFF_WRITE_FLAG: &str = "codex_coordinator_inline_handoff_write";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 469;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_COORDINATOR_INLINE_HANDOFF_WRITE_FLAG,
    description: "Tell a Codex coordinator to write its handoff as one quoted argument \
         (`boss handoff write --authorization ... --text '...'`) in the session-start brief, \
         credential redelivery and reset requests. That form matches the approved `boss handoff` \
         prefix and runs without the read-only sandbox, so a heredoc temp file can no longer fail \
         and raise a permission card. DEFAULT ON. Kill switch: set false to name the stdin \
         (`-`) form again; the Claude coordinator always uses stdin.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
