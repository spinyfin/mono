use crate::FeatureFlagSpec;

pub const END_TURN_WHILE_WAITING_FLAG: &str = "end_turn_while_waiting";

pub const RANK: u32 = 1001;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: END_TURN_WHILE_WAITING_FLAG,
    description: "Legacy policy, used only when native_command_waiting is off: tell workers to declare a wait and end their turn while a long build, test or CI run is in progress, and excuse running commands during that wait. Off restores the legacy in-turn polling instructions and reports every running command.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
