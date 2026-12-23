// Feature flag `merge_intent_scope_hold_veto`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_SCOPE_HOLD_VETO_FLAG: &str = "merge_intent_scope_hold_veto";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_SCOPE_HOLD_VETO_FLAG,
    description: "Refuse to re-approve a standing merge request's new head (from a clean review batch, a \
         completed AI review, or a repair review) while a review scope decision that holds the request \
         is unanswered. Disable to restore approval that ignores unanswered scope decisions.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
