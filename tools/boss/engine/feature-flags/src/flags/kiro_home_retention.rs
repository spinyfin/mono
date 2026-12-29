use crate::FeatureFlagSpec;

pub const KIRO_HOME_RETENTION_FLAG: &str = "kiro_home_retention";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KIRO_HOME_RETENTION_FLAG,
    description: "Reclaim expired recorded Kiro run homes during automatic retention passes. Off keeps Kiro homes while other harnesses continue sweeping.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
