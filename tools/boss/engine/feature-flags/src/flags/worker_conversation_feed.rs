use crate::FeatureFlagSpec;

/// Serves a worker run's conversation from its agent-host journal.
pub const WORKER_CONVERSATION_FEED_FLAG: &str = "worker_conversation_feed";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORKER_CONVERSATION_FEED_FLAG,
    description: "Serve the conversation of an agent-hosted worker run (brief, messages, tool calls, subagents, \
             retries) to the app, read from the run's ACP journal. DEFAULT ON. Disable to stop reading journals: \
             live panes go back to the terminal from the next live-state push, finished ones report the \
             conversation as unavailable, and live updates stop. Workers are unaffected either way.",
    category: "workers",
    default_enabled: true,
    capability_id: None,
};
pub const RANK: u32 = 1000;
