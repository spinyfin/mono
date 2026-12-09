// Feature flag `bg_coordinator_followup_triage`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for background coordinator follow-up proposal triage.
pub const BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG: &str = "bg_coordinator_followup_triage";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 467;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG,
    description: "Route pending worker follow-up proposals (`boss propose followup-task` / \
         `followup` attention groups) to the unattended background coordinator gatekeeper for \
         triage instead of leaving them unreviewed in attention groups. Accepted tasks are \
         created with autostart off (parked in the backlog). Requires `background_coordinator`. \
         DEFAULT OFF: when off, follow-up proposals stay in the originating task's attention \
         group exactly as before. Kill switch: set false to immediately fail open any active \
         `followup_proposals` gatekeeper events back to the attention group.",
    category: "coordinator",
    default_enabled: false,
    capability_id: None,
};
