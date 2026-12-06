// Feature flag `coordinator_experiment_flags`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Kill switch gating whether the interactive coordinator session may change
/// token-experiment flags.
pub const COORDINATOR_EXPERIMENT_FLAGS_FLAG: &str = "coordinator_experiment_flags";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 468;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_EXPERIMENT_FLAGS_FLAG,
    description: "Allow the interactive coordinator session to set and unset token-experiment flags \
         (each registered experiment key and its `_ab_split` companion) on the human's behalf. \
         Non-experiment flags, driver traffic split, and Codex Sol percentage remain human-only. \
         DEFAULT ON. Kill switch: set false to restore the unconditional human-only refusal for \
         all feature-flag changes from coordinator sessions.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
