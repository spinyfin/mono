use crate::FeatureFlagSpec;

pub const MERGE_CLICK_HISTORY_FLAG: &str = "merge_click_history";

pub const RANK: u32 = 1010;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MERGE_CLICK_HISTORY_FLAG,
    description: "Record every press of a Merge control in the macOS app's local click journal (including \
         presses on disabled controls) and serve it through `boss report merge-clicks` and \
         `bossctl merge-clicks`. Turn off to stop journaling clicks and refuse the history read; merge \
         behaviour is unchanged either way.",
    category: "merge",
    default_enabled: true,
    capability_id: None,
};
