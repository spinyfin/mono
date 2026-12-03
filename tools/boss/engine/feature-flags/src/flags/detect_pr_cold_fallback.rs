// Feature flag `detect_pr_cold_fallback`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 20;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "detect_pr_cold_fallback",
    description: "Run the `detect_pr` cold-path fallback (gh pr list --head) when the worker-hook \
         staging cache is empty on Stop. Disable to make empty-staging fall straight to \
         'no PR pushed' without consulting GitHub — recommended when the merge poller is \
         producing mis-binds.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
