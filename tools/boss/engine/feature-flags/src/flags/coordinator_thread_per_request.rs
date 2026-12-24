use crate::FeatureFlagSpec;

pub const COORDINATOR_THREAD_PER_REQUEST_FLAG: &str = "coordinator_thread_per_request";
pub const RANK: u32 = 465;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_THREAD_PER_REQUEST_FLAG,
    description: "Give each request to the coordinator a thread that resolves once its work is filed: work on the board never holds a thread open, discussing a filed item reopens its thread, and threads only a work item was holding open are resolved. DEFAULT ON. Disable to restore threads that stay open until their work finishes; threads already resolved stay resolved.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
