// Feature flag `deferred_scope_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 170;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "deferred_scope_proposals_seam",
    description: "Read worker_proposals rows before falling back to the legacy [deferred-scope] \
         marker parser in detect_and_record_deferred_scope (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md, implementation task 9 — the \
         deferred-scope seam migration, following the recipe `worker_signal_proposals_seam` \
         established). When on, an execution that already carries a worker_proposals row of kind \
         deferred_scope whose summary/reason match a detected marker skips that marker — \
         SubmitProposal's synchronous apply pipeline already wrote the audit line and attention item \
         at submission time, so re-parsing would just re-file the same event. When no such proposal \
         exists, the legacy marker parser still runs exactly as before, and every time it does the \
         worker_proposals.fallback_hit.deferred_scope counter increments and a WARN logs — the \
         counter is this seam's explicit exit criterion for eventually deleting the marker parser. \
         DEFAULT OFF: enable per operator once the proposal path is validated in staging. Kill \
         switch: set false to restore the pre-migration marker-only detection exactly.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
