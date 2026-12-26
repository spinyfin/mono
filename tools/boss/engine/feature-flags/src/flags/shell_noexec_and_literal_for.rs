use crate::FeatureFlagSpec;

pub const RANK: u32 = 1047;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "shell_noexec_and_literal_for",
    description: "Allow strict sh/bash/zsh -n syntax checks over literal script files and bounded literal for-loop expansion in worker command guards. Default on. Off restores the previous guard classification at the next guard call.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};
