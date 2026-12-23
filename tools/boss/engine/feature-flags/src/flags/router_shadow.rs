use crate::FeatureFlagSpec;

pub const ROUTER_SHADOW_FLAG: &str = "router_shadow";
pub const RANK: u32 = 2011;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ROUTER_SHADOW_FLAG,
    description: "Records a shadow router decision beside every legacy driver decision. Changes no launch. \
                  DEFAULT ON. Kill switch: set false to stop routing launches in shadow.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
