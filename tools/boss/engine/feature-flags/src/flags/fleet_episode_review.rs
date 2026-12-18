use crate::FeatureFlagSpec;

pub const FLEET_EPISODE_REVIEW_FLAG: &str = "fleet_episode_review";
pub const RANK: u32 = 2001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FLEET_EPISODE_REVIEW_FLAG,
    description: "Review engine-observed infrastructure, CI and merge-detection episodes. DEFAULT OFF. \
        Passive episode history continues while off; disabling suppresses queued reviews. \
        Enable with bossctl flags set fleet_episode_review on to review still-active eligible episodes.",
    category: "coordinator",
    default_enabled: false,
    capability_id: None,
};
