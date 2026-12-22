use crate::FeatureFlagSpec;

pub const COORDINATOR_CHAT_BOTTOM_VISIBILITY_FLAG: &str = "coordinator_chat_bottom_visibility";
pub const RANK: u32 = 1045;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CHAT_BOTTOM_VISIBILITY_FLAG,
    description: "Reconcile the coordinator chat Jump to latest button with measured bottom visibility after layout. \
         DEFAULT ON. Turn off to restore the previous follow-intent-based button in open chat panels. \
         Neither position forces a scroll or changes automatic following.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
