use crate::FeatureFlagSpec;

pub const RANK: u32 = 1041;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "experiment_readout_intervals",
    description: "Add launch and switch times plus per-metric treatment-versus-control intervals and verdicts to `boss cost experiment`. Default on; turn off to restore the report without them.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
