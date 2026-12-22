use crate::FeatureFlagSpec;

pub const SPLIT_PREREQUISITE_RESUME_FLAG: &str = "split_prerequisite_resume";
pub const RANK: u32 = 471;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SPLIT_PREREQUISITE_RESUME_FLAG,
    description: "Resume split work when its prerequisites finish, including items with a PR. Check the PR and sequence a revision, or continue in a new chore when the PR ended. OFF restores the previous dependency cascade and split creation path.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
