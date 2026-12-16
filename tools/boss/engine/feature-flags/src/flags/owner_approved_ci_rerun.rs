// Runtime kill switch for engine-executed owner-approved CI re-runs on
// non-infrastructure failures (`owner_approved_ci_rerun`).

use crate::FeatureFlagSpec;

/// Stable key for owner-approved bounded CI check re-runs.
pub const OWNER_APPROVED_CI_RERUN_FLAG: &str = "owner_approved_ci_rerun";

/// Debug-pane position: lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OWNER_APPROVED_CI_RERUN_FLAG,
    description: "Enable engine-executed CI check re-runs when the repo owner explicitly approves \
         re-running a specific failed check on a specific PR head via a bound gatekeeper card \
         (returning the PR to review without dispatching a credential-less worker, and allowing \
         coordinator `bossctl ci retry` only when that exact structured owner approval is unused). \
         DEFAULT ON. Kill switch: set off (`bossctl flags set owner_approved_ci_rerun off`) to \
         disable owner-approved CI re-run bindings and restore the previous behavior immediately.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
