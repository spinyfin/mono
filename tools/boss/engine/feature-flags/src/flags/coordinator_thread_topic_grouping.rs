use crate::FeatureFlagSpec;

pub const COORDINATOR_THREAD_TOPIC_GROUPING_FLAG: &str = "coordinator_thread_topic_grouping";
pub const RANK: u32 = 465;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_THREAD_TOPIC_GROUPING_FLAG,
    description: "Keep one conversation topic in one coordinator thread: agents and work items join the thread their turn already belongs to, and open threads that share a turn, agent, or main work item are combined. Also lets a thread report while its only unfinished items are filed but not set to start, and makes a reported thread active again when its work runs. DEFAULT ON. Disable to restore independent thread creation and the earlier lifecycle; threads already combined stay combined.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
