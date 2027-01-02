// Feature flag `codex_single_process_guard_chain`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the single-process Codex guard chain flag.
pub const CODEX_SINGLE_PROCESS_GUARD_CHAIN_FLAG: &str = "codex_single_process_guard_chain";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1047;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_SINGLE_PROCESS_GUARD_CHAIN_FLAG,
    description: "Run all armed Codex PreToolUse guards in one Python runner process per tool \
         call instead of one shell + hash-check Python + trace shim + guard interpreter per \
         guard. DEFAULT ON. Kill switch: set false with `bossctl flags set \
         codex_single_process_guard_chain false` to restore per-guard wrappers on the next \
         worker spawn.",
    category: "worker",
    default_enabled: true,
    capability_id: None,
};
