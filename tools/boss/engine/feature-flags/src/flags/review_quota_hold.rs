use crate::FeatureFlagSpec;

pub const REVIEW_QUOTA_HOLD_FLAG: &str = "review_quota_hold";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_QUOTA_HOLD_FLAG,
    description: "Hold reviewer launches while their configured driver's quota is exhausted, showing the reset time. Applies to every review tier, supervisors, post-merge reviews and review guides. Turn off to ignore quota snapshots for reviews; actual driver refusals still hold launches.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
