// Feature flag `worker_signal_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 160;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_signal_proposals_seam",
    description: "Read worker_proposals rows before falling back to the legacy [effort-escalation]/ \
         [blocked] marker parsers in detect_and_file_worker_signals (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md — the seam migration for \
         effort-escalation + blocked signals — the first seam migration, establishing the recipe later \
         seams follow). When on, an execution that already carries a worker_proposals row for a given \
         kind (effort_escalation or blocked) skips that kind's legacy marker parser entirely — \
         SubmitProposal's synchronous apply pipeline already filed the attention item at submission \
         time, so re-parsing would just re-file the same event. When no such proposal exists, the \
         legacy parser still runs exactly as before, and every time it does the matching \
         worker_proposals.fallback_hit.{effort_escalation,blocked} counter increments and a WARN logs \
         — the counter is this seam's explicit exit criterion for eventually deleting the marker \
         parser. The [blocked] marker itself is never deleted (bootstrap fallback of last resort); only \
         its role as the *primary* channel goes away once this flag is on and fallback goes quiet. \
         New prompts teach the effort proposal command regardless of this read-side flag. \
         DEFAULT OFF: enable per operator once the proposal path is validated in staging. Kill switch: \
         set false to restore the pre-migration marker-only detection exactly.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
