use crate::FeatureFlagSpec;

/// Runtime kill switch for the plain work-item history timeline.
pub const WORK_ITEM_HISTORY_PLAIN_TIMELINE_FLAG: &str = "work_item_history_plain_timeline";

pub const RANK: u32 = 2003;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORK_ITEM_HISTORY_PLAIN_TIMELINE_FLAG,
    description: "Plain work-item history: keep events in recorded order, fold the \
                  steps of one merge into a few events, name pull requests, show \
                  implementation run starts, and date PR head updates from the \
                  worker's publication. DEFAULT ON: kill switch. Turn off to \
                  restore the previous timeline and stop recording publication times.",
    category: "history",
    default_enabled: true,
    capability_id: None,
};
