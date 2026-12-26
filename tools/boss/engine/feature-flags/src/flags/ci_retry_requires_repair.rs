use crate::FeatureFlagSpec;

pub const CI_RETRY_REQUIRES_REPAIR_FLAG: &str = "ci_retry_requires_repair";
pub const RANK: u32 = 1008;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_RETRY_REQUIRES_REPAIR_FLAG,
    description: "Require a new commit for failed flaky-changed-test statuses and allow a budgeted fix after an unsuccessful CI retry. Turn off to restore legacy retry and attempt deduplication behavior.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
