use crate::FeatureFlagSpec;

pub const RANK: u32 = 465;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "coordinator_work_notice_provenance",
    description: "Suppress automatic revision lifecycle notices and describe owner-facing archival using recorded actor and reason. Off restores previous work notice behavior.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
