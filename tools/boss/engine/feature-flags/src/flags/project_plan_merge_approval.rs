// Feature flag `project_plan_merge_approval`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for approving otherwise clean design plan size and scope
/// disclosures directly through the normal Merge action in Review.
pub const PROJECT_PLAN_MERGE_APPROVAL_FLAG: &str = "project_plan_merge_approval";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 350;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_MERGE_APPROVAL_FLAG,
    description: "Advance otherwise clean design plans whose only remaining signoff is plan size \
         and/or Scope vs. the ask decisions to Review with structured disclosures, approved once by \
         the owner's deliberate Merge action on that exact reviewed head and plan. DEFAULT ON. \
         Kill switch: set false to restore pre-Review Yes/No escalation and convert in-flight \
         unapproved merge-signoff plans back to owner Yes/No cards \
         (`bossctl flags set project_plan_merge_approval off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
