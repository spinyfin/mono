use crate::FeatureFlagSpec;

pub const COORDINATOR_ATTACH_DURING_HISTORY_IMPORT_FLAG: &str = "coordinator_attach_during_history_import";
pub const RANK: u32 = 463;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_ATTACH_DURING_HISTORY_IMPORT_FLAG,
    description: "Attach an existing coordinator while startup history imports run. DEFAULT ON. \
        Turn off to make subsequent app attachments wait for archival again. \
        Retention of old chat generations waits separately so it cannot delete unarchived journals. \
        Replacing or clearing a chat service still waits for its archive worker during import.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
