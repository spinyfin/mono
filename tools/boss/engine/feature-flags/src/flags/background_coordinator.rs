// Feature flag `background_coordinator`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the background coordinator gatekeeper feature flag.
pub const FLAG_NAME: &str = "background_coordinator";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 465;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FLAG_NAME,
    description: "Route worker questions, bare declared-blocked runs, and live worker_blocked / \
         effort_escalation signals through the unattended background coordinator gatekeeper before \
         showing human question cards on Kanban Needs Attention. Deferred-scope follow-ups stay held \
         in Backlog until this flag is on and the origin has a pull request; a hold with no review \
         event files one owner attention after the coordinator queue bound. DEFAULT OFF: ships inert \
         until end-to-end acceptance completes and the flag is enabled. Kill switch: set false to \
         immediately fail open any active pending_gatekeeper questions to open human cards and \
         restore direct worker-to-human question routing. Fail-open does not release a deferred-scope \
         hold.",
    category: "coordinator",
    default_enabled: false,
    capability_id: None,
};
