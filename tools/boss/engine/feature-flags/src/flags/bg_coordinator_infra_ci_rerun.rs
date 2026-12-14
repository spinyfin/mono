// Runtime kill switch for background coordinator automatic infrastructure CI
// re-runs on the current PR head (`bg_coordinator_infra_ci_rerun`).

use crate::FeatureFlagSpec;

/// Stable key for background coordinator automatic per-head infrastructure CI re-runs.
pub const BG_COORDINATOR_INFRA_CI_RERUN_FLAG: &str = "bg_coordinator_infra_ci_rerun";

/// Debug-pane position: lower sorts first, ties break by name.
pub const RANK: u32 = 469;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_INFRA_CI_RERUN_FLAG,
    description: "Enable background coordinator automatic re-runs of infrastructure-failed CI checks \
         on the current PR head (including in-flight sibling check discovery, multi-check no-selector \
         infra retry, per-head-SHA retry bounding, card classification recording, and question-card \
         withdrawal after an audited CI retry). DEFAULT ON. Kill switch: set off \
         (`bossctl flags set bg_coordinator_infra_ci_rerun off`) to restore the previous per-hour \
         rate limit and question forwarding behaviour immediately.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
