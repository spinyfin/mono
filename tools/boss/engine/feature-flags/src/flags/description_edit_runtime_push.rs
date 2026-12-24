use crate::FeatureFlagSpec;

pub const DESCRIPTION_EDIT_RUNTIME_PUSH_FLAG: &str = "description_edit_runtime_push";
pub const RANK: u32 = 1041;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DESCRIPTION_EDIT_RUNTIME_PUSH_FLAG,
    description: "Publish an edit that changes only a card's description as a runtime-class push, so it \
        skips the product-wide execution reconcile and clients re-read one card. DEFAULT ON. Off \
        restores the reconcile and the full board refresh on every description edit.",
    category: "board",
    default_enabled: true,
    capability_id: None,
};
