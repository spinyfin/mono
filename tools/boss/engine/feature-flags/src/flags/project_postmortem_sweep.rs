// Feature flag `project_postmortem_sweep`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 130;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "project_postmortem_sweep",
    description: "Run the project-postmortem sweep (project_postmortem_sweep.rs), which \
         auto-schedules a design_postmortem task — and dispatches a worker for it — whenever a \
         project's implementation work drains to zero. Kill switch for incident \
         `postmortem-archived-fanout-2026-07-20`, where the sweep's boot-time backfill pass fanned \
         out across archived projects, where the resulting work was invisible on the board. DEFAULT ON: the archived-project \
         filter, bounded backfill, and delete-safe dedup gate this flag guards are the actual fix; \
         disable only if the sweep needs to be stopped again without a rebuild.",
    category: "postmortem",
    default_enabled: true,
    capability_id: None,
};
