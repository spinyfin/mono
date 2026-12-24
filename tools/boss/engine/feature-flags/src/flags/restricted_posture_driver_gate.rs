use crate::FeatureFlagSpec;

pub const RESTRICTED_POSTURE_DRIVER_GATE_FLAG: &str = "restricted_posture_driver_gate";
pub const RANK: u32 = 2012;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: RESTRICTED_POSTURE_DRIVER_GATE_FLAG,
    description: "Keep drivers that can only launch standard coding workers (opencode Bedrock) out of reviews, triage, answer, review-guide and progression runs; those go to another eligible driver. DEFAULT ON. Kill switch: set false to restore the previous eligibility.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
