// Feature flag `gatekeeper_card_effect_guard`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for raise-time validation of the effects wired to card options.
pub const GATEKEEPER_CARD_EFFECT_GUARD_FLAG: &str = "gatekeeper_card_effect_guard";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GATEKEEPER_CARD_EFFECT_GUARD_FLAG,
    description: "Reject a decision card at raise time when the engine would refuse one of its \
         options' effects (for example `archive_revision` aimed at the asking item), returning \
         the reason to whoever raised it. Also re-checks a worker card when it is forwarded to \
         the owner, and lets a replacement card retire one that fails. DEFAULT ON. Kill switch: set false to store such \
         cards as before (`bossctl flags set gatekeeper_card_effect_guard off`).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
