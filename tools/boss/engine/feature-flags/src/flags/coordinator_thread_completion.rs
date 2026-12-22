use crate::FeatureFlagSpec;

pub const COORDINATOR_THREAD_COMPLETION_FLAG: &str = "coordinator_thread_completion";
pub const RANK: u32 = 465;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_THREAD_COMPLETION_FLAG,
    description: "Reconcile coordinator research threads from durable native child completion notifications, including stale rows after history import. DEFAULT ON. Disable to restore parent-turn-only completion reconciliation.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
