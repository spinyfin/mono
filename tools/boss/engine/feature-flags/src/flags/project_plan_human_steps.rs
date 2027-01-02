// Feature flag `project_plan_human_steps`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for required-manual-step entries in design project plans.
pub const PROJECT_PLAN_HUMAN_STEPS_FLAG: &str = "project_plan_human_steps";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 349;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_HUMAN_STEPS_FLAG,
    description: "Allow required manual setup in design plans to become human_driven tasks. The design-worker \
         prompt, editorial review, validation, and task materialisation all honour this kill switch; off refuses \
         new human_step submissions and keeps stored human steps from becoming worker-dispatched tasks. DEFAULT ON. \
         Kill switch: set false to stop creating owner-assigned human steps \
         (`bossctl flags set project_plan_human_steps off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
