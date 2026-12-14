// Feature flag `bg_coordinator_workspace_retry`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for background-coordinator workspace-state retry resolution.
pub const BG_COORDINATOR_WORKSPACE_RETRY_FLAG: &str = "bg_coordinator_workspace_retry";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_WORKSPACE_RETRY_FLAG,
    description: "Allow the unattended background coordinator to resolve workspace-content or \
         provisioning pane-spawn failures (`boss gatekeeper resolve --outcome retry-workspace`) \
         by excluding the defective workspace for the retried execution, filing a \
         `workspace_state_defect` attention, withdrawing any pending owner question, and \
         re-dispatching onto a different workspace. DEFAULT ON. Kill switch: set false to refuse \
         `retry-workspace` resolution (`bossctl flags set bg_coordinator_workspace_retry off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
