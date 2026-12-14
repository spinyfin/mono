use crate::FeatureFlagSpec;

pub const RANK: u32 = 346;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "design_plan_completion_gate",
    description: "Require a stored implementation plan before successful design completion, including revisions. Disable to allow declarations, PR completion, no-op completion and reviewer admission without a stored plan.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
