use crate::FeatureFlagSpec;

pub const REVIEW_DRIVER_RECOVERY_FLAG: &str = "review_driver_recovery";
pub const RANK: u32 = 1002;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_DRIVER_RECOVERY_FLAG,
    description: "Move unstarted reviewers off provider holds longer than four hours or with unknown reset, preferring unused funded review drivers. Finish with completed reports when no eligible driver can run. Off restores waiting for assigned drivers; completed moves remain permanent.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
