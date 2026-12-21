use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const FORWARDED_QUESTION_REWRITES_FLAG: &str = "forwarded_question_rewrites";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FORWARDED_QUESTION_REWRITES_FLAG,
    description: "Show stored coordinator rewrites as forwarded cards' primary text. Default ON; off restores legacy field selection at runtime.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
