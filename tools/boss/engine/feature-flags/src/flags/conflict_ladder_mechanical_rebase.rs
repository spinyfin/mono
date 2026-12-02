// Feature flag `conflict_ladder_mechanical_rebase`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 110;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "conflict_ladder_mechanical_rebase",
    description: "Run engine-direct rebase and deterministic generated-lockfile regeneration before \
         worker fallback. Enabled by default so lockfile-only conflicts use their owning tools. \
         Set to false to disable all mechanical remediation, including lockfile regeneration.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
