use crate::FeatureFlagSpec;

pub const UNPIN_AUTOMATION_TRIAGE_FLAG: &str = "unpin_automation_triage";
pub const RANK: u32 = 1030;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: UNPIN_AUTOMATION_TRIAGE_FLAG,
    description: "Allocate automation triage and auto-worker slots from the traffic split like \
         other unpinned work, on the cheap tier. DEFAULT ON. Kill switch: set false to restore \
         the previous Claude/Opus pin on auto-worker slots and on automation triage at \
         allocation, lookup, coordinator driver resolution, and spawn. Already-launched runs \
         keep the driver they started with.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
