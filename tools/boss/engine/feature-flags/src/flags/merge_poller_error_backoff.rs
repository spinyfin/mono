use crate::FeatureFlagSpec;

pub const MERGE_POLLER_ERROR_BACKOFF_FLAG: &str = "merge_poller_error_backoff";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_POLLER_ERROR_BACKOFF_FLAG,
    description: "Apply the merge poller's per-URL error backoff, terminal-state demotion, idle dequeue throttling, CI-only Hot-to-Cold demotion, and stranded-blocked terminal retirement. Turn off to restore the previous behaviour: no per-URL backoff, no 15-minute dequeue throttle, no CI-only demotion, no 60-minute terminal recheck, and stranded-blocked merged/closed rows stay listed until another path retires them.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
