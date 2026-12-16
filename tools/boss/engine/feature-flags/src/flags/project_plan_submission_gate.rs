// Feature flag `project_plan_submission_gate`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for refusing project plans that cannot usefully enter editorial
/// review: no readable design doc PR, or nothing changed since the findings.
pub const PROJECT_PLAN_SUBMISSION_GATE_FLAG: &str = "project_plan_submission_gate";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 348;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_SUBMISSION_GATE_FLAG,
    description: "Refuse a project plan at submission, without using a review round, when its design \
         task has no readable design doc PR, or when the plan entries, edges and doc PR head are all \
         unchanged since a review that returned findings. Only applies while `background_coordinator` \
         is on. DEFAULT ON. Kill switch: set false to restore the previous behaviour, where both enter \
         review and count toward the round limit \
         (`bossctl flags set project_plan_submission_gate off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
