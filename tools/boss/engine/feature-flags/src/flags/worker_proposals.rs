// Feature flag `worker_proposals`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 150;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_proposals",
    description: "Master kill switch for the mediated worker-proposal API (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md). Every per-seam \
         migration flag (e.g. `worker_signal_proposals_seam`) is read as `worker_proposals && \
         <seam flag>` by both halves of its gate — the engine's proposals-first read path and \
         the worker-facing prompt text that teaches the `boss propose` verbs — so this one \
         switch takes every seam back to its pre-migration marker-only behavior at once, \
         independent of each seam's individual rollout state. DEFAULT OFF: flip on only once \
         `SubmitProposal`/`ListProposals` themselves are validated in \
         staging. Kill switch: set false to disable every proposal-backed seam immediately, \
         regardless of their individual flags.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
