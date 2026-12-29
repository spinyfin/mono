use crate::FeatureFlagSpec;

pub const PROJECT_PLAN_CONVERGENCE_REVIEW_FLAG: &str = "project_plan_convergence_review";
pub const RANK: u32 = 350;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_CONVERGENCE_REVIEW_FLAG,
    description: "Compare project plan reviews across rounds, question costly requirements, and offer an owner-approved simpler approach. Default ON. Off restores detailed-check-first guidance and Yes/No escalations; already-issued owner choices remain answerable.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
