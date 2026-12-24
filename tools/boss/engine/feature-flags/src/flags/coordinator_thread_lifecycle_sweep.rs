use crate::FeatureFlagSpec;

pub const COORDINATOR_THREAD_LIFECYCLE_SWEEP_FLAG: &str = "coordinator_thread_lifecycle_sweep";
pub const RANK: u32 = 2013;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_THREAD_LIFECYCLE_SWEEP_FLAG,
    description: "Run the periodic coordinator thread lifecycle sweep, which clears finished research and follow-up threads, expires inactive ones, and enforces a non-zero history retention. DEFAULT ON. Turning off leaves threads and history as they are; threads already cleared stay under Closed.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
