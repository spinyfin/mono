use crate::FeatureFlagSpec;

pub const RANK: u32 = 270;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "experiment_completed_run_verdict",
    description: "Compute experiment verdicts from settled executions, excluding live token counters and launch-only coverage gaps. Default on; turn off to restore live-run verdict sampling. Sample health still reports all enrolled families.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
