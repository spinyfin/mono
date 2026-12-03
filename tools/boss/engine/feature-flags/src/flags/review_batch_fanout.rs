// Feature flag `review_batch_fanout`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 10;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "review_batch_fanout",
    description: "Dispatch each eligible pull request to two independent Claude and Codex leaf reviewers, with durable per-role retry state. DEFAULT OFF — retain the established single-reviewer pipeline until the new fan-out path is explicitly enabled.",
    category: "review",
    default_enabled: false,
    capability_id: None,
};
