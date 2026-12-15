use crate::FeatureFlagSpec;

pub const CI_FLAKY_TEST_HISTORY_FLAG: &str = "ci_flaky_test_history";
pub const RANK: u32 = 1008;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_FLAKY_TEST_HISTORY_FLAG,
    description: "Classify test failures with contradicting passing target results in recent comparable Buildkite builds as flaky. DEFAULT ON. Turn off to restore log-only classification and stop the optional history reads. This never grants an infrastructure retry.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
