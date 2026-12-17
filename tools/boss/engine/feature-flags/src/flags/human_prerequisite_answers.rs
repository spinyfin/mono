// Answer-time kill switch for human confirmation gates.
use crate::FeatureFlagSpec;

pub const HUMAN_PREREQUISITE_ANSWERS_FLAG: &str = "human_prerequisite_answers";
pub const RANK: u32 = 470;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: HUMAN_PREREQUISITE_ANSWERS_FLAG,
    description: "On a declared yes-no-wait question, No creates a human-driven prerequisite and waits for its completion. DEFAULT ON. OFF restores restart on No, including open questions. Existing dependencies remain intact. While OFF, question cards still show the human-gate note and the \"No, wait\" label (the app derives both from the answer type, not this switch).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
