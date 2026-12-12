// Feature flag `merge_intent_lockfile_verification`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG: &str = "merge_intent_lockfile_verification";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_LOCKFILE_VERIFICATION_FLAG,
    description: "Verify generated lockfiles in post-repair merge-intent reviews by regenerating them \
         from the merged manifests in the repaired head and requiring byte-for-byte equality. \
         Set to false to require an inline JSON text patch for every generated lockfile as before. \
         Ordinary text files whose patch GitHub's JSON compare omits are recovered from the unified \
         diff on either setting.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
