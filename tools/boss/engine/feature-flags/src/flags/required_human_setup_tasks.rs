use crate::FeatureFlagSpec;

pub const REQUIRED_HUMAN_SETUP_TASKS_FLAG: &str = "required_human_setup_tasks";
pub const RANK: u32 = 472;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REQUIRED_HUMAN_SETUP_TASKS_FLAG,
    description: "Review blocked worker gaps for strictly required human-only setup. The background coordinator creates or updates one human-driven setup task per PR, links named dependent work, and archives setup when its PR closes unmerged. DEFAULT ON. Turning this off restores gap-only recording and stops setup review and lifecycle mutations.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
