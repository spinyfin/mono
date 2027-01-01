// Kill switch for classifying the CI setup script's remote executor connection
// timeout error line as infrastructure.

use crate::FeatureFlagSpec;

/// Feature flag name gating classification of `[ci-env] error: the remote
/// executor at <host> port <port> did not accept a connection within <n>s after
/// a <n>s retry window` as infrastructure.
pub const CI_REMOTE_EXECUTOR_CONNECT_FAILURE_FLAG: &str = "ci_remote_executor_connect_failure";

pub const RANK: u32 = 1044;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_REMOTE_EXECUTOR_CONNECT_FAILURE_FLAG,
    description: "Classify the CI setup script's terminal remote executor connection failure \
        (`[ci-env] error: the remote executor at <host> port <port> did not accept a connection \
        within <n>s after a <n>s retry window`) as `remote_execution_unavailable` infrastructure \
        so `bossctl ci log`, `bossctl ci retry`, and pre-dispatch infra triage treat it as \
        retryable within existing limits. Transient `retrying in` lines are ignored. \
        DEFAULT ON. Kill switch: set off (`bossctl flags set ci_remote_executor_connect_failure \
        off`) to restore the previous `indeterminate` classification with no restart or DB edit.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
