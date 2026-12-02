// Feature flag `editorial_controls`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 40;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "editorial_controls",
    description: "Enable editorial controls for agent-authored PRs and GitHub comments: injects the \
         [editorial-rules] block into worker prompts, and gates the PreToolUse \
         editorial evaluation path so `editorial_actions` audit rows are only written when \
         this flag is on. Does NOT block or enforce anything — no PreToolUse \
         hook currently blocks a gh pr|issue call, so a deny verdict is advisory only; \
         building that enforcement is separate, deferred work. With the flag off there is \
         no editorial telemetry at all. DEFAULT OFF — set to true to opt in. Kill switch: \
         set to false to make every editorial surface (prompt injection and audit writes) \
         a no-op without a rebuild.",
    category: "editorial",
    default_enabled: false,
    capability_id: None,
};
