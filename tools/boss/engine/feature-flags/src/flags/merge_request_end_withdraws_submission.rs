// Feature flag `merge_request_end_withdraws_submission`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_REQUEST_END_WITHDRAWS_SUBMISSION_FLAG: &str = "merge_request_end_withdraws_submission";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_REQUEST_END_WITHDRAWS_SUBMISSION_FLAG,
    description: "When a standing merge request ends (for example because a new revision started), also \
         withdraw what was submitted for it: take the PR out of GitHub's merge queue, turn auto-merge off, \
         or cancel the Trunk submission. Turn off to restore the previous behaviour, which ended only Boss's \
         record of the request and left the submission live.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
