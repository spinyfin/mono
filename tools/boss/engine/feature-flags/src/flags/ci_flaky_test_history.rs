use crate::FeatureFlagSpec;

pub const CI_FLAKY_TEST_HISTORY_FLAG: &str = "ci_flaky_test_history";
pub const RANK: u32 = 1008;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_FLAKY_TEST_HISTORY_FLAG,
    description: "Classify test failures as flaky when the same target passed on the same commit \
        in another Buildkite job. Passes on a different commit are shown as baseline context and \
        do not change the verdict. DEFAULT ON. Turn off to restore log-only classification and \
        stop the optional history reads. This never grants an infrastructure retry.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
