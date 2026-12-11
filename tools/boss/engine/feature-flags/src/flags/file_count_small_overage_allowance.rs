// Feature flag `file_count_small_overage_allowance`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for the small-overage allowance kill switch.
pub const FILE_COUNT_SMALL_OVERAGE_ALLOWANCE_FLAG: &str = "file_count_small_overage_allowance";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 166;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FILE_COUNT_SMALL_OVERAGE_ALLOWANCE_FLAG,
    description: "Allow a PR whose cumulative non-deleted file count is over the `change/file-count` \
         limit but within `ceil(limit * 1.1)` (for example 31–33 files against a limit of 30) to \
         proceed without a split or owner question. The engine records the allowance, returns the \
         exact `BYPASS_CHANGE_FILE_COUNT` directive for the commit description, and keeps the \
         declaration non-terminal so the worker can push and deliver. Applies to first \
         implementations and revisions; larger counts keep the existing automatic split and \
         near-limit question paths. DEFAULT ON. Kill switch: set false to restore the exact \
         pre-allowance behaviour, including no allowance rows being written.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
