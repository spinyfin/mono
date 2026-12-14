// Feature flag `non_blocking_review_finding_routing`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

pub const NON_BLOCKING_REVIEW_FINDING_ROUTING_FLAG: &str = "non_blocking_review_finding_routing";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: NON_BLOCKING_REVIEW_FINDING_ROUTING_FLAG,
    description: "Allow owners to route non-blocking automated PR review findings into a \
         revision on the open PR or a dependent follow-up after merge. Turning this off \
         refuses new routing mutations while keeping existing routed work and read-only \
         review state intact.",
    category: "review",
    default_enabled: true,
    capability_id: None,
};
