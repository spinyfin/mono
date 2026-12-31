// Runtime rollback for refreshing only the board cards a write affects.

use crate::FeatureFlagSpec;

pub const SCOPED_BOARD_REFRESH_FLAG: &str = "scoped_board_refresh";
pub const RANK: u32 = 1052;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SCOPED_BOARD_REFRESH_FLAG,
    description: "Refresh only the board cards a change affects when a project, dependency, \
         attention, idea, planner run, review batch or automation is written, and re-read a \
         waiting card only when its wait changed. DEFAULT ON. OFF restores a complete board \
         rebuild for each of those writes and a full re-read of every waiting card.",
    category: "board",
    default_enabled: true,
    capability_id: None,
};
