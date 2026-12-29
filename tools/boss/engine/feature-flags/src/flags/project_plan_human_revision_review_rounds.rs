// Feature flag `project_plan_human_revision_review_rounds`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for starting a fresh editorial-review series when a person
/// requests a design revision.
pub const PROJECT_PLAN_HUMAN_REVISION_REVIEW_ROUNDS_FLAG: &str = "project_plan_human_revision_review_rounds";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 349;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_HUMAN_REVISION_REVIEW_ROUNDS_FLAG,
    description: "Give each person-requested design revision a full set of project-plan editorial \
         review rounds. The first changed-plan submission from a revision a person filed (including \
         a comment-triggered design revision) starts at round 1 of 3; later submissions of that \
         same revision still stop at the cap. Engine-created revisions (review findings, CI, \
         merge conflicts, progression) keep the existing count. Unchanged resubmissions still do \
         not open a new review. DEFAULT ON. Kill switch: set false to restore counting every \
         resubmission toward the same 3-round cap (`bossctl flags set \
         project_plan_human_revision_review_rounds off`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
