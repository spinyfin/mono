// Feature flag `merge_intent_review_propose_agent`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the merge-intent-review short-agent-run feature flag.
pub const MERGE_INTENT_REVIEW_PROPOSE_AGENT_FLAG: &str = "merge_intent_review_propose_agent";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 246;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_REVIEW_PROPOSE_AGENT_FLAG,
    description: "Review whether an automatic repair of a PR still matches what was approved with a short workspace-less agent run on the `sonnet` family alias submitting through `boss propose merge-intent-review`. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set merge_intent_review_propose_agent false` to restore the direct Messages API utility-model call at runtime.",
    category: "review",
    default_enabled: true,
    capability_id: None,
};
