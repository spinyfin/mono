use crate::FeatureFlagSpec;

pub const RANK: u32 = 236;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "interpreter_exit_action_classification",
    description: "Recognize interpreter help and version actions as exiting instead of opening a stdin session. Default on. Off restores the previous tool-surface classification at the next guard call.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};
