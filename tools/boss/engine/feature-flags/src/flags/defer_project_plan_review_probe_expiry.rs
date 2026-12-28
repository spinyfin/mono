// Feature flag `defer_project_plan_review_probe_expiry`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for holding a still-queued project-plan review probe until the
/// worker's turn ends, then restarting its idle delivery budget.
pub const DEFER_PROJECT_PLAN_REVIEW_PROBE_EXPIRY_FLAG: &str = "defer_project_plan_review_probe_expiry";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 349;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DEFER_PROJECT_PLAN_REVIEW_PROBE_EXPIRY_FLAG,
    description: "Do not expire a still-queued ProjectPlanReview probe while its run is live and \
         Working; restart its 30-minute delivery budget when the turn ends so a real failure to \
         deliver to an idle worker is still caught. DEFAULT ON. Kill switch: set false to expire \
         from queue time even during a long turn (`bossctl flags set \
         defer_project_plan_review_probe_expiry off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
