use crate::FeatureFlagSpec;

pub const NATIVE_COMMAND_WAITING_FLAG: &str = "native_command_waiting";
pub const RANK: u32 = 1002;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: NATIVE_COMMAND_WAITING_FLAG,
    description: "Remove end-turn waiting guidance from worker prompts and rules so the agent runtime waits for commands in its own way. Pending commands remain unobserved even during a declared wait. Off restores the end_turn_while_waiting guidance and exception.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
