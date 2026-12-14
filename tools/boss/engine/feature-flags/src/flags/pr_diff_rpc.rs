// Kill switch for the read-only cached PR diff RPC (`GetPrDiff`).

use crate::FeatureFlagSpec;

/// Feature flag name gating the engine's read-only PR diff fetch RPC.
pub const PR_DIFF_RPC_FLAG: &str = "pr_diff_rpc";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1030;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PR_DIFF_RPC_FLAG,
    description: "Enable the read-only cached PR diff RPC (`GetPrDiff`) that fetches pull \
         request diffs on demand from GitHub. DEFAULT ON. Kill switch: set off \
         (`bossctl flags set pr_diff_rpc off`) to immediately reject PR diff fetches without \
         issuing GitHub requests.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
