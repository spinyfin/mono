// Feature flag `planner_mechanical_refactor_file_count_bypass`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the planner mechanical-refactor file-count exception.
pub const PLANNER_MECHANICAL_REFACTOR_FILE_COUNT_BYPASS_FLAG: &str = "planner_mechanical_refactor_file_count_bypass";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 168;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PLANNER_MECHANICAL_REFACTOR_FILE_COUNT_BYPASS_FLAG,
    description: "Accept a planner or project-plan entry over the estimated-file limit when it \
         records a non-empty `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor:` directive. Other \
         footprint limits still apply. DEFAULT ON. Kill switch: set false to restore the previous \
         behaviour (over-limit entries always rejected; bypass lines and descriptions are not \
         interpreted as file-count exceptions).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
