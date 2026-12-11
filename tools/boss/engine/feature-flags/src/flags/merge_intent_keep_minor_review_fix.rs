// Feature flag `merge_intent_keep_minor_review_fix`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG: &str = "merge_intent_keep_minor_review_fix";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG,
    description: "Keep a human's standing merge request held across automatic PR review-finding \
         revisions and reapply the merge automatically when CI is green and the revision diff \
         passes the minor-change significance review against the approved head. Default off \
         falls back to ending the merge request whenever automatic review creates a revision.",
    category: "conflict",
    default_enabled: false,
    capability_id: None,
};
