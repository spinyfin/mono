use crate::FeatureFlagSpec;

pub const TRANSIENT_RECOVERY_SWEEP_DEADLINE_FLAG: &str = "transient_recovery_sweep_deadline";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: TRANSIENT_RECOVERY_SWEEP_DEADLINE_FLAG,
    description: "Keep the periodic worker recovery deadline fixed while individual error events are reconciled. DEFAULT ON; off restores restarting the sweep delay after each event, which can starve Kiro recovery on a busy engine.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
