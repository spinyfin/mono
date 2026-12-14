// Feature flag `bg_coordinator_dependency_removal`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for audited background-coordinator dependency-edge removal.
pub const BG_COORDINATOR_DEPENDENCY_REMOVAL_FLAG: &str = "bg_coordinator_dependency_removal";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 469;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_DEPENDENCY_REMOVAL_FLAG,
    description: "Allow the unattended background coordinator, while handling an event, to remove a \
         blocks dependency edge that touches the event's item or its pull request chain, for example \
         a spurious edge that makes a needed prerequisite link a cycle. Each removal needs a reason \
         and is recorded with its before and after state in the event's audit trail. Waits that an \
         open owner card offers to remove stay owner-only. DEFAULT ON. Kill switch: set false to \
         refuse every background edge removal again, so the coordinator must forward the decision \
         (`bossctl flags set bg_coordinator_dependency_removal off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
