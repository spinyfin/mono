// Feature flag `bg_coordinator_resume_question_repair`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for background-coordinator re-brief/push-back of all-resume questions.
pub const BG_COORDINATOR_RESUME_QUESTION_REPAIR_FLAG: &str = "bg_coordinator_resume_question_repair";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_RESUME_QUESTION_REPAIR_FLAG,
    description: "Allow the unattended background coordinator to resolve a pending worker question \
         with re-brief or push-back when every option is a plain resume with no other bound effect. \
         The engine withdraws the question and starts one new run with the repaired brief or the \
         feedback. Park, archive, retry-CI, prerequisite, file-count bypass, and other bound options \
         stay owner-only. DEFAULT ON. Kill switch: set false to restore the previous human-only \
         refusal (`bossctl flags set bg_coordinator_resume_question_repair off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
