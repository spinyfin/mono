use crate::FeatureFlagSpec;

/// Runtime kill switch for attempt grouping and recorded-outcome titles on the
/// unified work-item history RPC payload.
pub const WORK_ITEM_HISTORY_ATTEMPT_STORY_FLAG: &str = "work_item_history_attempt_story";

pub const RANK: u32 = 1036;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORK_ITEM_HISTORY_ATTEMPT_STORY_FLAG,
    description: "Group work-item history events by attempt and title each \
                  attempt's end from recorded outcome, stale-reap cause, and last \
                  driver activity. DEFAULT ON: kill switch. Turn off to restore \
                  pre-grouping titles and omit attempt metadata.",
    category: "history",
    default_enabled: true,
    capability_id: None,
};
