use crate::FeatureFlagSpec;

pub const MERGE_INTENT_BOARD_FLAG: &str = "merge_intent_board";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_INTENT_BOARD_FLAG,
    description: "Keep active merge requests in Merging through checks, review, and repairs, and fold queued repair revisions onto their parent card (running ones follow merge_running_repair_cards). Disable to restore conflict-handoff-only Merging membership and separate running revision cards.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
