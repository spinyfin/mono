// Feature flag `worker_signal_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 160;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_signal_proposals_seam",
    description: "Read worker_proposals rows before falling back to the legacy [blocked] marker \
         parser in detect_and_file_worker_signals (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md — the first seam migration, \
         establishing the recipe later seams follow). Effort escalation uses \
         `boss propose effort-escalation --level <level> --reason \"<why>\"` unconditionally, \
         auto-applied synchronously under the `auto_apply_effort_escalation` flag (default ON; \
         kill switch falls back to a `worker_escalation` attention item), and leftover \
         `[effort-escalation]` marker text is handled corrective-only (replied to with a nudge \
         directing the worker to the proposal command, never parsed or applied). For `blocked`, \
         when this flag is on, an execution that already carries a matching `blocked` proposal \
         skips the legacy `[blocked]` marker parser because SubmitProposal's synchronous apply \
         pipeline already filed the attention item; when no matching proposal exists, the \
         `[blocked]` parser still runs as the retained bootstrap fallback of last resort and \
         increments worker_proposals.fallback_hit.blocked with a WARN log. DEFAULT OFF: enable \
         per operator once the blocked proposal path is validated in staging. Kill switch: set \
         false to restore marker-only `[blocked]` detection.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
