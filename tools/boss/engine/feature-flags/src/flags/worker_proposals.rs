// Feature flag `worker_proposals`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 150;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_proposals",
    description: "Master gate for the mediated worker-proposal API (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md). Every per-seam \
         migration flag (e.g. `worker_signal_proposals_seam`) is read as `worker_proposals && \
         <seam flag>`. Disabling it suppresses `boss propose` prompt instructions for every \
         seam and reverts seams with a fallback read path to that path. DEFAULT OFF: flip on \
         only once `SubmitProposal`/`ListProposals` themselves are validated in staging.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
