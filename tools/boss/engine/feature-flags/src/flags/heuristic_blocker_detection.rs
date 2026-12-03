// Feature flag `heuristic_blocker_detection`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 70;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "heuristic_blocker_detection",
    description: "Best-effort prose scan for worker guidance-asks ('I need explicit direction before \
         proceeding') on Stop, used only when the worker emitted neither the documented \
         `[effort-escalation]` nor `[blocked]` marker. Files a low-confidence attention item \
         flagged for manual verification. DEFAULT OFF — narrow phrase match but still a \
         heuristic; the marker is the contract, this is a net under it.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
