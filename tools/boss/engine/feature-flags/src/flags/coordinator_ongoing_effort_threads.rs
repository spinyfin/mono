use crate::FeatureFlagSpec;

pub const COORDINATOR_ONGOING_EFFORT_THREADS_FLAG: &str = "coordinator_ongoing_effort_threads";
pub const RANK: u32 = 468;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_ONGOING_EFFORT_THREADS_FLAG,
    description: "Promote sustained coordinator efforts, adopt and combine project threads, backfill their history, and follow linked work in the lifecycle sweep. DEFAULT ON. Disable to stop effort promotion, adoption, backfill and effort-specific lifecycle transitions; existing history tags and combined threads remain.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
