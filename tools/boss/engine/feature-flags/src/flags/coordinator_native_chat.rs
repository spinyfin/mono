use crate::FeatureFlagSpec;

/// Selects the ACP chat backend for the next coordinator session start or reset.
pub const COORDINATOR_NATIVE_CHAT_FLAG: &str = "coordinator_native_chat";

pub const RANK: u32 = 460;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_NATIVE_CHAT_FLAG,
    description: "Run the coordinator session on the ACP chat backend (`boss-agent-host` + Claude ACP adapter) \
             instead of an interactive terminal pane on the next coordinator start or reset (does not kill a running \
             coordinator). DEFAULT ON. The backend is usable: the native chat panel sends messages, shows tool \
             activity and answers permission requests. Disable and reset the coordinator to return to the terminal backend.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use crate::*;
    use tempfile::TempDir;

    #[test]
    fn coordinator_native_chat_flag_is_registered_and_defaults_on() {
        let spec = REGISTRY
            .iter()
            .find(|spec| spec.name == COORDINATOR_NATIVE_CHAT_FLAG)
            .expect("coordinator_native_chat must be in REGISTRY");
        assert!(spec.default_enabled);
        assert!(
            spec.description.contains("backend is usable"),
            "description must say the backend is usable now that the panel handles tools and permissions: {}",
            spec.description
        );
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(COORDINATOR_NATIVE_CHAT_FLAG));
        store.set(COORDINATOR_NATIVE_CHAT_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_NATIVE_CHAT_FLAG));
    }
}
