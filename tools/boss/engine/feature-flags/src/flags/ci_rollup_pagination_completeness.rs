// Feature flag `ci_rollup_pagination_completeness`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the paginated check rollup completeness flag.
pub const CI_ROLLUP_PAGINATION_COMPLETENESS_FLAG: &str = "ci_rollup_pagination_completeness";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1043;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_ROLLUP_PAGINATION_COMPLETENESS_FLAG,
    description: "Treat a PR's check results as complete once every page of them has been \
         read on the same commit, so PRs with more than 30 checks can settle. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set ci_rollup_pagination_completeness false` \
         to report such PRs as incomplete again.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
