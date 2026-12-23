// Feature flag `bg_coordinator_human_gates`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the background coordinator's human-gate verb.
pub const BG_COORDINATOR_HUMAN_GATES_FLAG: &str = "bg_coordinator_human_gates";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 471;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_HUMAN_GATES_FLAG,
    description: "Allow the unattended background coordinator, while handling an event, to add a \
         human-driven gate (a named work item with a brief that only a person completes) as a blocks \
         prerequisite of the event's item, in the same project, with `boss gatekeeper human-gate`. \
         The coordinator can then settle a \"not yet, wait for a person\" question itself instead \
         of forwarding a yes/no card; the item waits without a worker restart and dispatches when \
         the gate is done. Each gate is recorded in the event's audit trail and counts as the \
         event's one created item. DEFAULT ON. Kill switch: set false to refuse the verb again, so \
         the coordinator forwards such questions to the owner as before \
         (`bossctl flags set bg_coordinator_human_gates off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
