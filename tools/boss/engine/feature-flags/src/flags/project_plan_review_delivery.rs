// Feature flag `project_plan_review_delivery`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for reliable project-plan editorial review delivery, proposal-status
/// synchronization, and unchanged-resubmission deduplication.
pub const PROJECT_PLAN_REVIEW_DELIVERY_FLAG: &str = "project_plan_review_delivery";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 347;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_REVIEW_DELIVERY_FLAG,
    description: "Deliver background-coordinator project-plan editorial review verdicts reliably to \
         waiting design and design-revision workers, mirror live review status onto `worker_proposals`, \
         avoid reopening review rounds on unchanged same-head resubmissions, preserve the 3-round cap \
         across resubmissions, and surface undeliverable review results as stuck runs instead of \
         leaving workers idle. DEFAULT ON. Kill switch: set false to restore legacy delivery and \
         round-reset behaviour (`bossctl flags set project_plan_review_delivery off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
