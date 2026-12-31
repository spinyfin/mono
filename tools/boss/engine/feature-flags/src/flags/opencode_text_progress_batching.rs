use crate::FeatureFlagSpec;

pub const OPENCODE_TEXT_PROGRESS_BATCHING_FLAG: &str = "opencode_text_progress_batching";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENCODE_TEXT_PROGRESS_BATCHING_FLAG,
    description: "Coalesce OpenCode streamed-text progress heartbeats to one per second per session. Disable to restore a heartbeat for every chunk; journal text and tool/lifecycle events are unchanged.",
    category: "workers",
    default_enabled: true,
    capability_id: None,
};
pub const RANK: u32 = 1000;
