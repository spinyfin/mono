use crate::FeatureFlagSpec;

pub const COORDINATOR_INCREMENTAL_HISTORY_IMPORT_FLAG: &str = "coordinator_incremental_history_import";

pub const RANK: u32 = 465;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_INCREMENTAL_HISTORY_IMPORT_FLAG,
    description: "Skip chat generations and transcripts that have not changed since the history import last stored them. DEFAULT ON. Turn off to read and re-store the whole history on every engine start.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
