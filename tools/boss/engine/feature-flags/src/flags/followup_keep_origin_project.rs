use crate::FeatureFlagSpec;

pub const FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG: &str = "followup_keep_origin_project";
pub const RANK: u32 = 1001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG,
    description: "Keep accepted follow-ups and candidates in the originating task's project, even when proposed as a chore. Off restores the previous placement; explicit no-project and project choices still apply.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
