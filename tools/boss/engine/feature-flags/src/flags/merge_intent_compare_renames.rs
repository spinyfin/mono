// Feature flag `merge_intent_compare_renames`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_COMPARE_RENAMES_FLAG: &str = "merge_intent_compare_renames";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_COMPARE_RENAMES_FLAG,
    description: "Compare renamed and copied files when checking that an automatic conflict \
         fix kept the approved changes. Disable to restore the previous hold that treated every \
         patchless rename as incomparable.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
