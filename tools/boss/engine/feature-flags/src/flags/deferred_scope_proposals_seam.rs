// Feature flag `deferred_scope_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 170;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "deferred_scope_proposals_seam",
    description: "Teach workers to declare deferred scope through \
         `boss propose deferred-scope` (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md). SubmitProposal's \
         synchronous apply pipeline writes the audit line and attention item at submission \
         time. Transcript `[deferred-scope]` markers are not scanned. DEFAULT OFF: enable \
         per operator once the proposal path is validated in staging; this flag only gates \
         prompt teaching and does not re-enable transcript scanning.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
