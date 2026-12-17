use crate::FeatureFlagSpec;

pub const PAGED_DONE_HISTORY_FLAG: &str = "paged_done_history";
pub const RANK: u32 = 1040;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PAGED_DONE_HISTORY_FLAG,
    description: "Page and search completed navigator families independently of the live board, \
        and query repository URLs without historical cards. DEFAULT ON. Off restores the \
        app's full-history board requests.",
    category: "board",
    default_enabled: true,
    capability_id: None,
};
