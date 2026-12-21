// Feature flag `merge_intent_review_fix_settlement`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG: &str = "merge_intent_review_fix_settlement";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG,
    description: "Resolve held review-fix merge requests deterministically when a trivial/no-op \
         review skip settles the review-fix push, after intermediate conflict/CI repairs, or \
         when review-guide completion and retry backoffs wake settlement.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
