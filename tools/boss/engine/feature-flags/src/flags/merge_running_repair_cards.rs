use crate::FeatureFlagSpec;

pub const MERGE_RUNNING_REPAIR_CARDS_FLAG: &str = "merge_running_repair_cards";
pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_RUNNING_REPAIR_CARDS_FLAG,
    description: "While a merge is requested, give a repair revision with a running worker its own Doing card; the original card stays in Merging. Disable to fold running repairs onto the original card.",
    category: "conflict",
    default_enabled: true,
    capability_id: None,
};
