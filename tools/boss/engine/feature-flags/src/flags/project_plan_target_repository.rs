use crate::FeatureFlagSpec;

pub const PROJECT_PLAN_TARGET_REPOSITORY_FLAG: &str = "project_plan_target_repository";
pub const RANK: u32 = 348;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROJECT_PLAN_TARGET_REPOSITORY_FLAG,
    description: "Honor declared project-plan repositories: require one active product owner and hold \
        cross-repository tasks with a visible repository mismatch, preserving project dependencies. \
        Default on. Off restores inherited-repository materialization and disables these holds.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
