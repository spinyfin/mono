// Feature flag `merge_intent_end_reconciliation`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_INTENT_END_RECONCILIATION_FLAG: &str = "merge_intent_end_reconciliation";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_END_RECONCILIATION_FLAG,
    description: "Reconcile stale conflict state when a standing merge request ends: the merge-intent end \
         trigger clears the task's merge-conflict queue-departure badge, and conflict-fix revisions that \
         already sit in review with only failed, unpublished implementation runs are retired. Turn off to \
         restore the previous behaviour, which left both the badge and those revision rows alone.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
