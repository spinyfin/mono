// Feature flag `single_stop_decision_card`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for raising one actionable card per stopped run.
pub const SINGLE_STOP_DECISION_CARD_FLAG: &str = "single_stop_decision_card";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SINGLE_STOP_DECISION_CARD_FLAG,
    description: "Raise one card when a run stops on a question it already asked, and make \
         every answer on a stop card carry out its consequence: add the stated change to \
         the brief and queue a run, park, or decline. A stop with no earlier question asks \
         for a typed answer instead of offering a brief edit. DEFAULT ON. Kill switch: set \
         false to restore the separate question and stop cards with their old buttons \
         (`bossctl flags set single_stop_decision_card off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
