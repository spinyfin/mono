use crate::FeatureFlagSpec;

pub const COST_REVIEW_ATTRIBUTION_FLAG: &str = "cost_review_attribution";
pub const RANK: u32 = 1040;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COST_REVIEW_ATTRIBUTION_FLAG,
    description: "Resolve recorded PR outcomes and review-round cost attribution. DEFAULT ON. Turn off to skip the additional reporting reads; attribution and review-yield cost become unavailable.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
