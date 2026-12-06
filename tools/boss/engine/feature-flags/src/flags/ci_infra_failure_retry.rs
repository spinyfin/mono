// Kill switch for automatic CI infrastructure failure classification, retry,
// and attempt refund before dispatching a CI-fix worker.

use crate::FeatureFlagSpec;

/// Feature flag name gating pre-dispatch CI infrastructure failure triage.
pub const CI_INFRA_FAILURE_RETRY_FLAG: &str = "ci_infra_failure_retry";

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_INFRA_FAILURE_RETRY_FLAG,
    description: "Classify failing Buildkite CI jobs against an explicit infrastructure-failure \
        signature table (disk full / ENOSPC, Bazel exit 34 or cache IOException, Buildkite agent \
        lost / expired / disconnected, bzlmod external-repo corruption, remote execution \
        unavailable) before dispatching a CI-fix worker. On a match, retries that Buildkite job \
        once via the API without consuming a CI-fix attempt, records host and same-host retry \
        status, and refunds the preceding CI-fix attempt when its follow-up build hit infra. \
        DEFAULT ON. Kill switch: set off (`bossctl flags set ci_infra_failure_retry off`) to \
        restore the pre-existing path immediately with no restart or DB edit.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
