// Feature flag `followup_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 180;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "followup_proposals_seam",
    description: "Teach workers to propose follow-ups through `boss propose followup-task` \
         (design: worker-proposal-api-replace-fragile-worker-to-engine-seams.md). \
         stage_followup_task_in_transaction upserts each proposed follow-up into the \
         originating task's `followup` attention group at submission time. At completion, \
         reconcile_task_followups still reads the engine-owned structured-output artifact \
         as a counted fallback (worker_proposals.fallback_hit.followup_task) for entries a \
         proposal did not already cover. Transcript `FOLLOWUPS:` blocks and the LLM \
         extraction backstop are not used. DEFAULT OFF: enable per operator once the \
         proposal path is validated in staging. Kill switch: set false to restore the \
         pre-migration prompt wording.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};
