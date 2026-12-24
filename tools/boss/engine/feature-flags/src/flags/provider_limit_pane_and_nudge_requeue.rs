// Feature flag `provider_limit_pane_and_nudge_requeue`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG: &str = "provider_limit_pane_and_nudge_requeue";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1005;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG,
    description: "Classify a live worker stopped by a visible provider usage-limit dialog (such as \
         Grok Build's weekly limit dialog) or failing auto-nudge delivery while its driver is marked \
         quota-exhausted as stopped by a provider limit, requeuing the work through the provider-limit \
         path instead of counting undeliverable nudges against the run. DEFAULT ON; off restores the \
         previous nudge-delivery failure handling.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
