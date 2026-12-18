// Feature flag `claude_quota_phased_probe`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const CLAUDE_QUOTA_PHASED_PROBE_FLAG: &str = "claude_quota_phased_probe";

/// Position in the debug pane; beside the other quota probe switch.
pub const RANK: u32 = 531;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLAUDE_QUOTA_PHASED_PROBE_FLAG,
    description: "Run the Claude quota probe (`claude -p /usage`) without the user's hooks and MCP \
         servers, keep a complete answer even when the CLI or one of its descendants is slow to \
         exit, stop the whole process group of an abandoned attempt, and say in a timeout which \
         phase stalled. The 25-second answer deadline is unchanged. DEFAULT ON. Kill switch: set \
         false to restore the plain run that waits for the CLI to exit and close its output, \
         immediately and without restarting.",
    category: "quota",
    default_enabled: true,
    capability_id: None,
};
