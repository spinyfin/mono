// Kill switch for putting failing test cases into the CI-fix revision brief.

use crate::FeatureFlagSpec;

/// Feature flag name gating failing-test selection for CI-fix briefs.
pub const CI_FIX_FAILING_TEST_LINES_FLAG: &str = "ci_fix_failing_test_lines";

pub const RANK: u32 = 1042;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_FIX_FAILING_TEST_LINES_FLAG,
    description: "When the engine gathers the log excerpt for a CI-fix revision, read the full \
        logs of up to four failing jobs and put the failing test cases, with their assertion or \
        error lines, into the worker's brief, so the worker can find the failure without CI \
        provider credentials. DEFAULT ON. Kill switch: set off (`bossctl flags set \
        ci_fix_failing_test_lines off`) to store only the last 100 lines of the first failing \
        job's log again and restore creation before the control tail read, without creating \
        revisions on cancellation during detailed gathering. When on, evidence is gathered \
        before creation and cancellation creates the revision. No restart or DB edit is needed.",
    category: "ci",
    default_enabled: true,
    capability_id: None,
};
