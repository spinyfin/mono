// Feature flag `project_plan_value_review`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the value judgement in project-plan editorial review.
pub const PROJECT_PLAN_VALUE_REVIEW_FLAG: &str = "project_plan_value_review";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 348;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_VALUE_REVIEW_FLAG,
    description: "Judge project plans on value as well as shape: the plan review applies named checks \
         against the project goal, asks the owner to approve oversized plans, and design workers are told \
         what those checks require. DEFAULT ON. Kill switch: set false to restore the shape-only review \
         (`bossctl flags set project_plan_value_review off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
