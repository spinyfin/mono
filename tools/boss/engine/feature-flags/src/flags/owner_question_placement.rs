use crate::FeatureFlagSpec;

pub const OWNER_QUESTION_PLACEMENT_FLAG: &str = "owner_question_placement";
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OWNER_QUESTION_PLACEMENT_FLAG,
    description: "Keep open owner questions in Needs Attention even when another revision is queued or running. Default on; turn off to restore writer-first board and navigator placement.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
