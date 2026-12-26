use crate::FeatureFlagSpec;

pub const ACTIVITY_EVENTS_FLAG: &str = "activity_events";
pub const RANK: u32 = 1050;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ACTIVITY_EVENTS_FLAG,
    description: "Record review starts and ends, owner questions and required CI failures in the task status ledger, and refresh the product when one is recorded.",
    category: "history",
    default_enabled: true,
    capability_id: None,
};
