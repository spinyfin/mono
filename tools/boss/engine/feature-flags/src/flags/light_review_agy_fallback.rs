use crate::FeatureFlagSpec;

pub const LIGHT_REVIEW_AGY_FALLBACK_FLAG: &str = "light_review_agy_fallback";
pub const RANK: u32 = 1001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: LIGHT_REVIEW_AGY_FALLBACK_FLAG,
    description: "Route unstarted light single-reviewer pre-merge batches to agy's light model while Claude quota is exhausted. Rechecks parked batches; waits when both drivers are unavailable. Turn off to restore always-Claude routing. Running reviews keep their driver; reviewer pairs and supervisors are unchanged.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
