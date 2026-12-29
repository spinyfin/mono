use crate::FeatureFlagSpec;

pub const COORDINATOR_CHAT_AGENT_STATUS_CLOCK_FLAG: &str = "coordinator_chat_agent_status_clock";
pub const RANK: u32 = 1046;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_CHAT_AGENT_STATUS_CLOCK_FLAG,
    description: "Update running coordinator agent elapsed-time labels on a shared one-second clock \
         independent of the transcript's SwiftUI animation schedule. DEFAULT ON. \
         Turn off to restore TimelineView in open chat panels and worker conversation panes. \
         Both paths update once per second.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
