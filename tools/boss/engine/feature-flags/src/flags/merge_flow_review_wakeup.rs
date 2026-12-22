// Feature flag `merge_flow_review_wakeup`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_FLOW_REVIEW_WAKEUP_FLAG: &str = "merge_flow_review_wakeup";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_FLOW_REVIEW_WAKEUP_FLAG,
    description: "Wake waiting merge requests immediately on the in-process event bus when a \
         review verdict is applied, a review is skipped, a review run or batch ends without a \
         verdict, a review hold or scope decision settles, or a CI remediation completes, so \
         active merge intents re-evaluate against the reviewed head and continue through \
         main-snapshot verification and enqueue without waiting for another PR poll change. \
         Also continues bounce settlement in the same pass when an already-completed full-pair \
         review can be reused. Turn off to suppress these wakeups and restore the previous \
         two-pass bounce settlement and immediate failed-batch redispatch. When enabled, \
         recorded delta-review batches use an attempt-scaled retry delay.",
    category: "merge",
    default_enabled: true,
    capability_id: None,
};
