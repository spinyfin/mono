// Feature flag `project_plan_scope_review`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for scope-vs-ask enforcement in design docs and project-plan
/// editorial review.
pub const PROJECT_PLAN_SCOPE_REVIEW_FLAG: &str = "project_plan_scope_review";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 349;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_SCOPE_REVIEW_FLAG,
    description: "Require a mandatory `Scope vs. the ask` section first in design docs and enforce \
         scope-alignment and owner-escalation checks in project plan review. DEFAULT ON. Kill switch: \
         set false to disable the section requirement and scope-vs-ask review rules \
         (`bossctl flags set project_plan_scope_review off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
