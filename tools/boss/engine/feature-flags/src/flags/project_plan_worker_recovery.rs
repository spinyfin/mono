use crate::FeatureFlagSpec;

pub const RANK: u32 = 169;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "project_plan_worker_recovery",
    description: "Route manual project-plan requests without a submitted plan to a design worker. DEFAULT ON. Disable to report the missing plan without creating a design task. Neither position calls the planner API.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
