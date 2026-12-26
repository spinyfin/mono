// Feature flag `review_fix_hold_withdraws_trunk_submission`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const REVIEW_FIX_HOLD_WITHDRAWS_TRUNK_SUBMISSION_FLAG: &str = "review_fix_hold_withdraws_trunk_submission";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_FIX_HOLD_WITHDRAWS_TRUNK_SUBMISSION_FLAG,
    description: "While a review fix holds a merge request, take the PR out of Trunk's merge queue and \
                  submit it again when the hold is released.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
