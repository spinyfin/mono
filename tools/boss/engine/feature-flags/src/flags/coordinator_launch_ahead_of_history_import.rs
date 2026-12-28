use crate::FeatureFlagSpec;

pub const COORDINATOR_LAUNCH_AHEAD_OF_HISTORY_IMPORT_FLAG: &str = "coordinator_launch_ahead_of_history_import";

pub const RANK: u32 = 464;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_LAUNCH_AHEAD_OF_HISTORY_IMPORT_FLAG,
    description: "Launch a new coordinator while the startup history import is still running, deferring old chat retention until the import finishes. DEFAULT ON. Turn off to make a new coordinator wait for the import again.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
