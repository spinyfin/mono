use crate::FeatureFlagSpec;

pub const HUMAN_GATE_QUESTION_GUARD_FLAG: &str = "human_gate_question_guard";
pub const RANK: u32 = 472;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: HUMAN_GATE_QUESTION_GUARD_FLAG,
    description: "Check the autonomous resolution limit before creating a coordinator human gate, and refuse forwarding or raising another decision while that gate blocks the item. Default ON. Turn off to restore the previous gate and card admission behavior; existing gates remain in place.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
