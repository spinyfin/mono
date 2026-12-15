use crate::FeatureFlagSpec;

pub const RANK: u32 = 183;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "candidate_decisions",
    description: "Allow owner acceptance, rejection and restoration of stored work candidates.",
    category: "attentions",
    default_enabled: true,
    capability_id: None,
};
