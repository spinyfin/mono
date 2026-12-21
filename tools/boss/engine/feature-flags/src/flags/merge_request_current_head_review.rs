// Feature flag `merge_request_current_head_review`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_REQUEST_CURRENT_HEAD_REVIEW_FLAG: &str = "merge_request_current_head_review";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_REQUEST_CURRENT_HEAD_REVIEW_FLAG,
    description: "Ensure an active merge request whose next step is pre-merge AI review always gets a review on \
         the current head, even when max_review_cycles or single_review_pass has been reached, a skipped_cycle_cap \
         verdict was recorded on the head, or an older head's review completed as stale_head. The cycle cap still \
         limits automatic review churn when no merge request is waiting. Turn off to restore the previous cycle-cap \
         and skip-suppression behaviour.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
