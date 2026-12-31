// Feature flag `worker_effort_escalation_caps_at_large`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the worker-escalation `max` cap.
pub const WORKER_EFFORT_ESCALATION_CAPS_AT_LARGE_FLAG: &str = "worker_effort_escalation_caps_at_large";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 164;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORKER_EFFORT_ESCALATION_CAPS_AT_LARGE_FLAG,
    description: "Automatic application of worker `boss propose effort-escalation` stops at `large`. \
         A request for `max` is recorded in the proposal audit trail and a prominent notice, the \
         worker is told only a human can set `max`, and the current run continues at its existing \
         level with no effort change and no re-dispatch. A lower request never overwrites higher \
         stored effort: the run is released to re-dispatch at the stored level. Humans can still set `max` from the app \
         or CLI (`--effort max`). DEFAULT ON. Kill switch: set false to restore honouring worker \
         `max` (update effort, file the prominent notice, notify the background coordinator, and \
         release the run) and overwriting stored effort with the requested level.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
