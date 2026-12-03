// Feature flag `attentions_questions_backstop`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 50;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "attentions_questions_backstop",
    description: "Extraction backstop for the attentions questions pipeline (design: attentions.md). \
         When a design-doc PR ships no `<slug>.attentions.json` manifest, scan the doc's \
         'Risks / open questions' section and synthesise `prompt`-type attentions flagged \
         `confidence_source = extracted`. DEFAULT OFF — lower-trust path, enable once the \
         primary manifest path is proven stable.",
    category: "attentions",
    default_enabled: false,
    capability_id: None,
};
