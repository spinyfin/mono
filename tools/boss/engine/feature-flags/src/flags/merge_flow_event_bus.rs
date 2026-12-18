// Feature flag `merge_flow_event_bus`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const MERGE_FLOW_EVENT_BUS_FLAG: &str = "merge_flow_event_bus";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_FLOW_EVENT_BUS_FLAG,
    description: "Drive merge-flow reconcilers (conflict resolution, merge retry once checks are green, \
         and merge-intent settlement) immediately from in-process event-bus topics published on merge-queue \
         dequeue, direct-merge failure, PR mergeability changing to conflicting, and conflict resolution \
         completion, with the periodic merge-poller sweep remaining as a backstop. Turn off to restore the \
         previous sweep-only behaviour.",
    category: "merge",
    default_enabled: true,
    capability_id: None,
};
