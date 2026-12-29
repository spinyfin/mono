use crate::FeatureFlagSpec;

pub const KIRO_EXPERIMENT_ENROLMENT_FLAG: &str = "kiro_experiment_enrolment";
pub const RANK: u32 = 1042;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KIRO_EXPERIMENT_ENROLMENT_FLAG,
    description: "Let Kiro families join experiments according to each experiment's declared applicable drivers. Token means and token verdicts still exclude credit-billed Kiro runs. When off, a family first launched on Kiro is not_applicable at launch and at readout regardless of declared scope, with no restart.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
