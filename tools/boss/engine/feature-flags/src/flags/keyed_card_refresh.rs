// Runtime rollback for the macOS board's per-card refresh after an engine update.

use crate::FeatureFlagSpec;

pub const KEYED_CARD_REFRESH_FLAG: &str = "keyed_card_refresh";
pub const RANK: u32 = 1048;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KEYED_CARD_REFRESH_FLAG,
    description: "Refresh only the board cards an engine update changed, plus the cards that \
         depend on them (prerequisites, origin, revisions), instead of every mounted card. \
         DEFAULT ON. Turn off to restore the full refresh of every mounted card on each \
         engine update.",
    category: "board",
    default_enabled: true,
    capability_id: None,
};
