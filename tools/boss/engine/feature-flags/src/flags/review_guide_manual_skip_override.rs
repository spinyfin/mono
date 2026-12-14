use crate::FeatureFlagSpec;

pub const RANK: u32 = 528;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "review_guide_manual_skip_override",
    description: "Allow explicit review-guide generation for automatically skipped document PRs.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
