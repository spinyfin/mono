use crate::FeatureFlagSpec;

pub const RANK: u32 = 1005;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "hung_wait_probe_retry_escalate",
    description: "Retry failed hung-wait probes with backoff, escalate after bounded failures, and escalate genuinely_stuck stale workers instead of skipping. Off restores single-attempt episode dedup and the two-hour auto-reap bar.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
