use crate::FeatureFlagSpec;

pub const RANK: u32 = 184;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "reveal_board_showability",
    description: "Reject reveals of archived products, archived tasks and folded revisions without a board host before contacting the app.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
