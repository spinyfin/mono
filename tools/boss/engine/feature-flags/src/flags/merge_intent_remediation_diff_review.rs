// Feature flag `merge_intent_remediation_diff_review`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG: &str = "merge_intent_remediation_diff_review";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_REMEDIATION_DIFF_REVIEW_FLAG,
    description: "Once a merge has been requested, scope automatic pre-merge AI reviews of merge-flow \
         remediations (conflict resolutions, rebases, and CI fixes) to the remediation's own diff \
         between the approved head and the new head (excluding base-branch changes), and allow only \
         findings inside that diff to block or end the merge request while recording and surfacing \
         findings elsewhere in the PR as non-blocking review findings or follow-up work. Disable to \
         restore full-PR review and verdict materialization on remediation pushes.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
