// Feature flag `merge_intent_background_review`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the background merge-intent-review feature flag.
pub const MERGE_INTENT_BACKGROUND_REVIEW_FLAG: &str = "merge_intent_background_review";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 247;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_BACKGROUND_REVIEW_FLAG,
    description: "Run merge-intent reviews on bounded background tasks instead of on the merge poller loop. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set merge_intent_background_review false` to await reviews inline again, \
         each limited to 50 seconds, ignoring pending and recorded background runs.",
    category: "review",
    default_enabled: true,
    capability_id: None,
};
