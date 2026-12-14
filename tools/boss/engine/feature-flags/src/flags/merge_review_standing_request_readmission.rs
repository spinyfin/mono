// Feature flag `merge_review_standing_request_readmission`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_REVIEW_STANDING_REQUEST_READMISSION_FLAG: &str = "merge_review_standing_request_readmission";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_REVIEW_STANDING_REQUEST_READMISSION_FLAG,
    description: "Admit a fresh pre-merge AI review for the current head while a standing merge request is active, \
         including after the merge flow itself pushes a new head. Turn off to restore the previous admission \
         behaviour, where only existing batch states (failed under the generation cap, or completed with a \
         stale-head verdict) make the deferred admission sweep re-admit a review.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
