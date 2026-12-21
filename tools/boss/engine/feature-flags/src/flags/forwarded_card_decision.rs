// Feature flag `forwarded_card_decision`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for requiring a real owner decision on forwarded stop cards.
pub const FORWARDED_CARD_DECISION_FLAG: &str = "forwarded_card_decision";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FORWARDED_CARD_DECISION_FLAG,
    description: "Require a forwarded declared-incomplete card to state the real owner \
         decision, a recommendation, and what each existing button will do. Refuse the \
         generic worker-stop card and refuse stacking a second card beside an already-open \
         question. DEFAULT ON. Kill switch: set false to restore passing the stored \
         decision through (`bossctl flags set forwarded_card_decision off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
