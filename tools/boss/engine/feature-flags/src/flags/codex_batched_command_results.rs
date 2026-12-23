// Feature flag `codex_batched_command_results`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the batched Codex command results flag.
pub const CODEX_BATCHED_COMMAND_RESULTS_FLAG: &str = "codex_batched_command_results";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1046;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_BATCHED_COMMAND_RESULTS_FLAG,
    description: "Recognise each command's result when one Codex JavaScript cell runs several \
         (separate result blocks or `Promise.allSettled` wrappers), so finished commands stop \
         reading as unobserved. A command without an attributable result stays open. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set codex_batched_command_results false` to \
         restore single-result handling, without a restart.",
    category: "worker",
    default_enabled: true,
    capability_id: None,
};
