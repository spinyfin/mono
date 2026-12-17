// Kill switch for the read-only cached PR file contents RPC (`GetPrFileContents`).

use crate::FeatureFlagSpec;

/// Feature flag name gating the engine's read-only PR file contents fetch RPC.
pub const PR_FILE_CONTENTS_RPC_FLAG: &str = "pr_file_contents_rpc";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1031;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PR_FILE_CONTENTS_RPC_FLAG,
    description: "Enable the read-only cached PR file contents RPC (`GetPrFileContents`) that fetches pull \
         request file contents on demand from GitHub. DEFAULT ON. Kill switch: set off \
         (`bossctl flags set pr_file_contents_rpc off`) to immediately reject PR file contents fetches without \
         issuing GitHub requests.",
    category: "github",
    default_enabled: true,
    capability_id: None,
};
