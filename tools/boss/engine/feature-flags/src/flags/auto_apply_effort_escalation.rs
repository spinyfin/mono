// Feature flag `auto_apply_effort_escalation`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 165;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "auto_apply_effort_escalation",
    description: "Synchronously apply accepted `boss propose effort-escalation` proposals inside the \
         engine: update the work item's `effort_level` with provenance (`effort_matched_rule = \
         \"worker escalation\"`, `effort_reasons` set to the worker's reason verbatim), record an \
         audit entry, notify the background coordinator (notify-only gatekeeper ingress), tell the \
         worker in the proposal response that the new level applies on next dispatch, and release \
         the current run so it does not sit idle holding a slot. Automatic application of worker \
         requests stops at `large` when `worker_effort_escalation_caps_at_large` is on (the \
         default); a request for `max` is recorded without changing effort or releasing the run. \
         Non-task work items (product/project design, triage) still file a `worker_escalation` \
         attention instead of changing effort, except for a `max` request under that cap, which \
         records a non-pausing notice. DEFAULT ON. Kill switch: set false to restore the \
         previous behaviour (file an open `worker_escalation` attention item and pause the \
         auto-nudge loop until manually acknowledged).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
