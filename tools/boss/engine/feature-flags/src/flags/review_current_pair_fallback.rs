use crate::FeatureFlagSpec;

pub const REVIEW_CURRENT_PAIR_FALLBACK_FLAG: &str = "review_current_pair_fallback";
pub const RANK: u32 = 1003;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_CURRENT_PAIR_FALLBACK_FLAG,
    description: "Re-resolve unavailable unstarted pre-merge reviewers against the current reviewer pair and funded eligible fallbacks on creation, dispatch and parked re-checks. Off restores the solo fallback and long-hold recovery rules; completed moves remain permanent.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
