// Runtime kill switch for structured work-item provenance recording and
// projection (`work_item_provenance`).

use crate::FeatureFlagSpec;

/// Stable key for structured work-item provenance recording and projection.
pub const WORK_ITEM_PROVENANCE_FLAG: &str = "work_item_provenance";

/// Debug-pane position: lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORK_ITEM_PROVENANCE_FLAG,
    description: "Record immutable creation-time provenance and project structured `Task.provenance` \
         on single-item, creation, and board reads. DEFAULT ON. Kill switch: set off \
         (`bossctl flags set work_item_provenance off`) to stop writing creation-provenance rows \
         and omit `Task.provenance` immediately without restarting the engine.",
    category: "board",
    default_enabled: true,
    capability_id: None,
};
