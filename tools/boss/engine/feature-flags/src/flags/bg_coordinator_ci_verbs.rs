// Kill switch for background coordinator CI job log read and infrastructure
// retry verbs (`bossctl ci log` and `bossctl ci retry`).

use crate::FeatureFlagSpec;

/// Feature flag name gating background coordinator access to CI log read and
/// infrastructure-classified job retry RPCs.
pub const BG_COORDINATOR_CI_VERBS_FLAG: &str = "bg_coordinator_ci_verbs";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 466;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_COORDINATOR_CI_VERBS_FLAG,
    description: "Allow the unattended background coordinator to read failing CI job logs \
         (`bossctl ci log`) and retry infrastructure-classified CI jobs (`bossctl ci retry`, \
         rate-limited and audited in the gatekeeper digest). DEFAULT ON. Kill switch: set off \
         (`bossctl flags set bg_coordinator_ci_verbs off`) to immediately block background \
         coordinator CI log reads and retries at the RPC confinement boundary.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
