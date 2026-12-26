use crate::FeatureFlagSpec;

/// Key of the shutdown takeover-drain kill switch.
pub const COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG: &str = "coordinator_shutdown_takeover_drain";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 480;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG,
    description: "Wait for the agent host's takeover boundary when a chat service shuts down with \
         its takeover handshake still unacknowledged, so the orphaned handshake cannot displace a \
         later client. DEFAULT ON. Turn off to restore immediate shutdown; an unresponsive host can \
         then stall graceful shutdown for up to the takeover timeout.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn coordinator_shutdown_takeover_drain_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG),
            "coordinator_shutdown_takeover_drain must default enabled"
        );

        store.set(COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG));
    }
}
