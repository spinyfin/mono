// Feature flag `coordinator_config_writes`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Kill switch gating whether the interactive coordinator session may change
/// runtime configuration on the human's behalf.
pub const COORDINATOR_CONFIG_WRITES_FLAG: &str = "coordinator_config_writes";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 468;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CONFIG_WRITES_FLAG,
    description: "Allow the interactive coordinator session to change runtime configuration on the \
         human's behalf: any feature flag except this permission switch, the driver traffic split, \
         and the Codex Sol percentage. DEFAULT ON. Kill switch: set false to restore the human-only \
         refusal for all four verbs; only the human may change this switch.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
