use crate::FeatureFlagSpec;

pub const HUMAN_TASK_PLACEMENT_FLAG: &str = "human_task_placement";
pub const RANK: u32 = 470;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: HUMAN_TASK_PLACEMENT_FLAG,
    description: "Place unfinished, unparked human-driven root tasks with no unfinished dependency in Review > Needs Attention and refuse dragging them to Doing or Backlog. Default on; turn off to restore previous placement and drag behaviour.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
