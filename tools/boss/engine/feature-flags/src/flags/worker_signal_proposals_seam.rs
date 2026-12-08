// Feature flag `worker_signal_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 160;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_signal_proposals_seam",
    description: "Teach workers to report effort-escalation and blockers through \
         `boss propose effort-escalation` and `boss propose blocked` (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md). SubmitProposal's \
         synchronous apply pipeline files the attention item at submission time. Transcript \
         markers and guidance-ask prose are not scanned. DEFAULT OFF: enable per operator \
         once the proposal path is validated in staging; this flag only gates prompt \
         teaching and does not re-enable transcript scanning.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
