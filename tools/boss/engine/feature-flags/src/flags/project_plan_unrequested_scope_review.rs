// Feature flag `project_plan_unrequested_scope_review`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for checking unrequested additions and original-ask baseline
/// in design docs and project-plan editorial review.
pub const PROJECT_PLAN_UNREQUESTED_SCOPE_REVIEW_FLAG: &str = "project_plan_unrequested_scope_review";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 349;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_UNREQUESTED_SCOPE_REVIEW_FLAG,
    description: "Leave out unrequested features, screens, commands, or settings (including ones \
         answering open questions in a brief) in design docs and project plan review, send back \
         unneeded unrequested additions via request-changes instead of escalating to the owner, and \
         measure scope against the original ask rather than earlier drafts. DEFAULT ON. Kill switch: \
         set false to restore the previous `Scope vs. the ask` and plan review guidance \
         (`bossctl flags set project_plan_unrequested_scope_review off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
