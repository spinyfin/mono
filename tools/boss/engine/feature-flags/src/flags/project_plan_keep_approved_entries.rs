// Feature flag `project_plan_keep_approved_entries`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for keeping an approved project plan approved when a design or
/// design revision resubmits identical plan entries.
pub const PROJECT_PLAN_KEEP_APPROVED_ENTRIES_FLAG: &str = "project_plan_keep_approved_entries";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 348;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_KEEP_APPROVED_ENTRIES_FLAG,
    description: "Keep an approved project plan approved when a design or design revision resubmits \
         the same entries, edges and merge-order hints, even on a new PR head (for example after a \
         doc-only revision) or after the plan-review rules changed: no new review round, no owner \
         card. Revisions of a design are also told to resubmit only a changed plan. Changed entries \
         are still reviewed normally. DEFAULT ON. Kill switch: set false to restore re-review of \
         identical plans on a new PR head (`bossctl flags set project_plan_keep_approved_entries off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
