// Runtime kill switch for binding an engine-executed CI re-run to the
// `retry_ci` option of a multiple-choice card (`multiple_choice_ci_rerun`).

use crate::FeatureFlagSpec;

/// Stable key for CI re-run bindings on multiple-choice cards.
pub const MULTIPLE_CHOICE_CI_RERUN_FLAG: &str = "multiple_choice_ci_rerun";

/// Debug-pane position: lower sorts first, ties break by name.
pub const RANK: u32 = 471;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MULTIPLE_CHOICE_CI_RERUN_FLAG,
    description: "Let the gatekeeper bind a specific failed CI check and PR head to the \
         `retry_ci` option of a forwarded multiple-choice card, so the repo owner choosing it makes \
         the engine run the provider re-run itself. Requires `owner_approved_ci_rerun`. \
         DEFAULT ON. Kill switch: set off (`bossctl flags set multiple_choice_ci_rerun off`) to \
         refuse new bindings and give already-bound cards their previous behavior (the choice \
         resets CI remediation state and restarts a worker).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
