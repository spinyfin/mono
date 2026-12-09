// Feature flag `followup_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 180;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "followup_proposals_seam",
    description: "Count worker_proposals.fallback_hit.followup_task when completion reads a follow-up from the structured-output artifact that no proposal covered. Counting also requires worker_proposals. Follow-up proposal guidance and submission are unconditional; this flag does not control fallback ingestion. Transcript FOLLOWUPS blocks and the LLM extraction backstop are not used.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};
