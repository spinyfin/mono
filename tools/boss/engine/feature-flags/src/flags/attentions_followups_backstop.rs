// Feature flag `attentions_followups_backstop`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 60;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "attentions_followups_backstop",
    description: "Extraction backstop for the attentions followups pipeline (design: attentions.md). \
         When a completing worker emits no structured `FOLLOWUPS:` block, run a lightweight \
         supervisor LLM pass over the transcript tail to extract candidate followups flagged \
         `confidence_source = extracted`. DEFAULT OFF — requires an Anthropic API key and \
         carries model-call cost; enable once the primary sentinel path is proven stable.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};
