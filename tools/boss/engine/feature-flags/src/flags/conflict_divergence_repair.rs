// Feature flag `conflict_divergence_repair`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 111;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "conflict_divergence_repair",
    description: "Before resolving rebase conflicts (`boss engine conflicts resolve-rebase`, which \
         `cube workspace local-rebase` runs), repair a jj change on the branch that has more than \
         one visible commit: abandon a copy whose patch is identical and already applied below it, \
         otherwise give the copy a fresh change id and keep both patches. Enabled by default. Set \
         to false to restore the previous behaviour, which refuses with \"change ... is divergent\".",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
