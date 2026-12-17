use crate::FeatureFlagSpec;

pub const END_TURN_WHILE_WAITING_FLAG: &str = "end_turn_while_waiting";

pub const RANK: u32 = 1001;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: END_TURN_WHILE_WAITING_FLAG,
    description: "Tell workers to declare a wait and end their turn while a long build, test or CI run is in progress, instead of polling inside the turn, and do not report a running codex command as unobserved while such a wait is declared. Off restores the in-turn waiting instructions and reports every running command.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
