use crate::FeatureFlagSpec;

/// Runtime kill switch for the unified work-item history RPC (`GetWorkItemHistory`)
/// and durable review-guide view observations.
pub const WORK_ITEM_HISTORY_RPC_FLAG: &str = "work_item_history_rpc";

pub const RANK: u32 = 1030;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORK_ITEM_HISTORY_RPC_FLAG,
    description: "Serve the unified work-item chronological history RPC (`GetWorkItemHistory`) and record \
                  durable `review_guide_viewed` observations when a review guide is opened. DEFAULT ON: kill \
                  switch. Turn off to disable `GetWorkItemHistory` and skip writing guide-view audit rows.",
    category: "history",
    default_enabled: true,
    capability_id: None,
};
