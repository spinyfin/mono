// Feature flag `gatekeeper_over_limit_split_guard`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for guarding background-coordinator triage against over-limit split
/// races and unwired-effect owner question cards.
pub const GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG: &str = "gatekeeper_over_limit_split_guard";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG,
    description: "Enable `boss gatekeeper resolve --outcome split` for atomic over-limit split \
         enactment in background-coordinator triage (disabled and refused as `human_only` when \
         off), defer non-split over-limit escalations to the engine's automatic over-limit split \
         path, refuse `RaiseCard` / `Forward` owner cards that ask whether to split an over-limit \
         change or promise unwired answer effects, refuse `RaiseCard` while the target item has \
         unfinished executions, and automatically retire pre-existing split questions and active \
         worker gatekeeper events with a note when an over-limit split runs. DEFAULT ON. Kill \
         switch: set false to restore the previous behaviour immediately (`bossctl flags set \
         gatekeeper_over_limit_split_guard off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
