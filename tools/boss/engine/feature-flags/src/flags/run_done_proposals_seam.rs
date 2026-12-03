// Feature flag `run_done_proposals_seam`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 190;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "run_done_proposals_seam",
    description: "Make run completion wait for the worker's own `boss propose done` declaration instead \
         of inferring it from the bound PR's state (design: \
         worker-proposal-api-replace-fragile-worker-to-engine-seams.md). Two effects. (1) The \
         satisfied-deliverable gate's HEALTH-ALONE arm — 'the bound PR is open, mergeable and \
         CI-clean, so the run must be finished' — additionally requires a run_done declaration. That \
         predicate is trivially true at t=0 for any run dispatched against an existing open PR, which \
         is why revisions were being finalized 78s in with nothing pushed; without a declaration the \
         run is now held by run_done_backstop rather than terminalized. The merged / merge-queue / \
         conflict-cleared arms are untouched: each is a real delta or proof the deliverable has left \
         the worker's hands. (2) The no-op terminal reads the `run_done --outcome \
         no_changes_needed` declaration (the only no-op channel; the legacy NO_CHANGES_NEEDED text \
         marker is retired and not consulted, with or without this flag), so the declaration also \
         covers the kinds that never open a PR. DEFAULT OFF: enable per operator once the proposal \
         path is validated in staging. Kill switch: set false to restore today's inference exactly — the gate stops asking for a \
         declaration and the backstop never runs.",
    category: "completion",
    default_enabled: false,
    capability_id: None,
};
