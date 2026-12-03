use crate::*;

/// Selects the ACP chat backend for the next coordinator session start or reset.
pub const COORDINATOR_NATIVE_CHAT_FLAG: &str = "coordinator_native_chat";

pub const RANK: u32 = 460;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
            name: COORDINATOR_NATIVE_CHAT_FLAG,
            description: "Run the coordinator session on the ACP chat backend (`boss-agent-host` + Claude ACP adapter) \
             instead of an interactive terminal pane on the next coordinator start or reset (does not kill a running \
             coordinator). DEFAULT OFF. The backend is usable: the native chat panel sends messages, shows tool \
             activity and answers permission requests. It stays off by default while the panel is rolled out. \
             Disable and reset the coordinator to return to the terminal backend.",
            category: "coordinator",
            default_enabled: false,
            capability_id: None,
        };
