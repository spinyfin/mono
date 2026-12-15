use crate::FeatureFlagSpec;

pub const APPROVED_PLAN_EXISTING_TASKS_FLAG: &str = "approved_plan_existing_tasks";
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: APPROVED_PLAN_EXISTING_TASKS_FLAG,
    description: "Materialise approved stored project plans alongside existing project tasks, \
        deduplicating plan rows by name and validating their combined graph. Set false to restore \
        the pre-seeded-project refusal unless the operator passes --force.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
