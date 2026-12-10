// Feature flag `gatekeeper_pickup_deadlines`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for pickup-based gatekeeper deadlines.
pub const GATEKEEPER_PICKUP_DEADLINES_FLAG: &str = "gatekeeper_pickup_deadlines";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 468;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GATEKEEPER_PICKUP_DEADLINES_FLAG,
    description: "Start each gatekeeper event's evaluation deadline when the background \
         coordinator picks it up instead of when it was queued, and bound time spent queued \
         separately with a much longer limit, so a burst of events (a flag turning on, an engine \
         restart, a backlog sweep) is evaluated over time instead of timing out untriaged. Events \
         that exceed either bound still fail open to passthrough. DEFAULT OFF: when off, both \
         deadlines count from enqueue (180s queued, 300s evaluating) exactly as before.",
    category: "coordinator",
    default_enabled: false,
    capability_id: None,
};
