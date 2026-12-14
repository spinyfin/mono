// Feature flag `major_deferred_scope_owner_gate`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the major deferred-scope owner-question gate kill switch.
pub const MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG: &str = "major_deferred_scope_owner_gate";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 167;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG,
    description: "Route deferred-scope declarations that cover more than half of a deliverable \
         (or state that the requirement or target was revised or reduced) to the repo owner as \
         a question on the originating item instead of automatically creating a follow-up. \
         Minor deferrals (<= 50%) and declarations without parseable counts keep today's \
         automatic follow-up behaviour. DEFAULT ON. Kill switch: set false to restore automatic \
         follow-up creation for all deferred-scope declarations at runtime.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
