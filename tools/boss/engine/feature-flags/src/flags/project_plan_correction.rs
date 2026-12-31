// Feature flag `project_plan_correction`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for updating planned tasks when a later PR corrects an approved
/// design's implementation plan.
pub const PROJECT_PLAN_CORRECTION_FLAG: &str = "project_plan_correction";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 349;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_CORRECTION_FLAG,
    description: "When a later change corrects a design whose plan was already approved, require \
         the updated plan, hold unstarted tasks the correction touches, and update those tasks \
         when the correcting PR merges. DEFAULT ON. Kill switch: set false to restore the \
         previous behaviour (`bossctl flags set project_plan_correction off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
