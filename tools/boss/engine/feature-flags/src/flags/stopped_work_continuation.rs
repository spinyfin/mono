use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const STOPPED_WORK_CONTINUATION_FLAG: &str = "stopped_work_continuation";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: STOPPED_WORK_CONTINUATION_FLAG,
    description: "Continue re-briefed PR owners through revisions, require a queued replacement before retiring a stop question, and offer PR-aware stop-card actions. Off restores the previous re-brief and stop-card behaviour.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
