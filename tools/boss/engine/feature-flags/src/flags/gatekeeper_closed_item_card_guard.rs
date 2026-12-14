// Feature flag `gatekeeper_closed_item_card_guard`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for guarding gatekeeper card publication against closed items.
pub const GATEKEEPER_CLOSED_ITEM_CARD_GUARD_FLAG: &str = "gatekeeper_closed_item_card_guard";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 469;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GATEKEEPER_CLOSED_ITEM_CARD_GUARD_FLAG,
    description: "Prevent background-coordinator card publication (`publish_card`, `Forward`, \
         and `RaiseCard`) from reopening or raising worker cards on `done`/`archived` items, \
         withdrawing them as `item_closed` instead. DEFAULT ON. Kill switch: set false to \
         restore the previous unconditional card publication behaviour immediately \
         (`bossctl flags set gatekeeper_closed_item_card_guard off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
