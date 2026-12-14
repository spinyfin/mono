// Feature flag `merge_intent_delta_ai_review`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_DELTA_AI_REVIEW_FLAG: &str = "merge_intent_delta_ai_review";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_DELTA_AI_REVIEW_FLAG,
    description: "When an automatic fix updates a PR after merge was requested and the diff check \
         flags changes, automatically run the normal AI reviewer pair on the delta since the \
         approved head instead of asking the owner to confirm the merge. Clean reviews re-approve \
         the new head and continue merging; blocking findings create a normal findings revision \
         while keeping the merge request standing. Only changes needing owner judgement (such as \
         reversing a recorded owner decision or touching out-of-scope files beyond conflict \
         resolution) ask the owner. Disable to restore the owner confirmation question.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
