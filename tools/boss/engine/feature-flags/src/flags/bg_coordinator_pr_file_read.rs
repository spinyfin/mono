// Kill switch for paged background coordinator reads of pull request files via
// `boss gatekeeper pr-content`, and for the complete-read requirement on project
// plan approvals that depends on them.

use crate::FeatureFlagSpec;

/// Stable key for the background coordinator pull request file read kill switch.
pub const BG_COORDINATOR_PR_FILE_READ_FLAG: &str = "bg_coordinator_pr_file_read";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 467;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_PR_FILE_READ_FLAG,
    description: "Let the unattended background coordinator read any file of the pull request its \
         active event belongs to, page by page at the pull request head, via \
         `boss gatekeeper pr-content`, and refuse a project plan approval until every page of \
         the design document was read in that turn. DEFAULT ON. Kill switch: set false to \
         refuse `GetGatekeeperPrFile` RPCs and drop the complete-read requirement on plan \
         approvals, without restarting the engine.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
