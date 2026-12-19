use crate::FeatureFlagSpec;

pub const BG_CROSS_PRODUCT_CREATION_FLAG: &str = "bg_cross_product_creation";
pub const RANK: u32 = 1044;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BG_CROSS_PRODUCT_CREATION_FLAG,
    description: "Let the background coordinator create an accepted follow-up, or a prerequisite from a confirmed question, in the active product that owns the target repository named for it, linked to the originating item, and repair an item filed in the wrong product by replacing it in the owning product. Turn off to restore the refusals: background creation must stay in the asking product and no repair verb is available. Items already created or repaired this way keep their records.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
