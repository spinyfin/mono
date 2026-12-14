use crate::FeatureFlagSpec;

pub const MERGE_REPAIR_RETURN_TO_READY_FLAG: &str = "merge_repair_return_to_ready";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_REPAIR_RETURN_TO_READY_FLAG,
    description: "End merge requests when automatic repairs exceed PR scope, reverse a recorded owner decision, or cannot be checked against main. Show the reason on the Ready card and retire old merge-decision questions. Disable to restore confirmation questions for new assessments and stop question recovery.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
