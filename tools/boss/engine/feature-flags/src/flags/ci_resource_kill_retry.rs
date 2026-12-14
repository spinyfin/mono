use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const CI_RESOURCE_KILL_RETRY_FLAG: &str = "ci_resource_kill_retry";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_RESOURCE_KILL_RETRY_FLAG,
    description: "Classify Bazel process_wrapper SIGKILL exits without compiler diagnostics as infrastructure, allowing existing bounded CI retries. DEFAULT ON; turn off to refuse resource-kill retries without restarting.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
