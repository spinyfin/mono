use crate::FeatureFlagSpec;

pub const COALESCE_REJECTED_WORK_TREE_REFETCH_FLAG: &str = "coalesce_rejected_work_tree_refetch";
pub const RANK: u32 = 1042;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COALESCE_REJECTED_WORK_TREE_REFETCH_FLAG,
    description: "Coalesce recovery after a work_tree snapshot is rejected as stale behind a newer \
        revision and request a delta instead of an immediate full delta=false reload. When writes keep \
        every snapshot stale for 5 seconds, apply one and keep the rows updated since it was read. \
        DEFAULT ON. Off restores the immediate uncoalesced delta=false refetch on every rejected \
        snapshot, and never applies a stale one.",
    category: "board",
    default_enabled: true,
    capability_id: None,
};
