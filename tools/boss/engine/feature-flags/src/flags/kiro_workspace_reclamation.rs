use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "kiro_workspace_reclamation",
    description: "Record ownership of empty Kiro workspace directories and reclaim them at teardown or the next launch. Off restores provisioning without workspace reclamation; foreign configuration remains refused.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
