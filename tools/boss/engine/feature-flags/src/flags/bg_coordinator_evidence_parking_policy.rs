use crate::FeatureFlagSpec;

/// Runtime override for intermittent-failure briefs and trigger-backed parking.
pub const BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG: &str = "bg_coordinator_evidence_parking_policy";
pub const RANK: u32 = 470;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG,
    description: "Require intermittent-failure briefs to attempt deterministic reproduction and ship permanent diagnostics, and parking to name a real unpark trigger. DEFAULT ON. Disable to restore earlier brief acceptance and parking guidance on the next coordinator turn, including existing sessions.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
