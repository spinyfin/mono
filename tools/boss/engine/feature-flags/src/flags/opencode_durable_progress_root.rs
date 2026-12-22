use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const OPENCODE_DURABLE_PROGRESS_ROOT_FLAG: &str = "opencode_durable_progress_root";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENCODE_DURABLE_PROGRESS_ROOT_FLAG,
    description: "Watch OpenCode's durable journal directory directly. Off restores the previous home/sessions ingress path on the next launch or reattachment; already prepared readers keep their root. Does not change routing or directory validation.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
