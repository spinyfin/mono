// Kill switch for carrying a long CI log's earlier Bazel failure lines into
// the CI failure classifier's bounded log window.

use crate::FeatureFlagSpec;

/// Feature flag name gating the classifier's earlier-failure-lines window.
pub const CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG: &str = "ci_classifier_early_failure_lines";

pub const RANK: u32 = 1006;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG,
    description: "When a failed CI job's log is longer than the classifier's trailing window, \
        carry the earlier Bazel failure blocks (`ERROR:` action headers with their output, \
        `FAIL: //`, `TIMEOUT: //`) ahead of that window, so per-target `(Exit 34)` remote \
        transfer errors or compile errors printed long before Bazel's `Build did NOT complete \
        successfully` summary still decide the infra / deterministic verdict used by \
        `bossctl ci log`, the coordinator's `ci retry` gatekeeper, and pre-dispatch infra triage. \
        DEFAULT ON. Kill switch: set off (`bossctl flags set ci_classifier_early_failure_lines \
        off`) to classify only the trailing window again, with no restart or DB edit.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
