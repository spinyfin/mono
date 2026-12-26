// Feature flag `secondary_idle_watch`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the non-spawning idle `WatchConversation` kill switch.
pub const SECONDARY_IDLE_WATCH_FLAG: &str = "secondary_idle_watch";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 493;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SECONDARY_IDLE_WATCH_FLAG,
    description: "Serve WatchConversation on a reaped secondary coordinator as an idle \
         stream without spawning a session. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set secondary_idle_watch false` to restore the previous \
         spawn-on-watch path (`live_or_ensure`).",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::SECONDARY_IDLE_WATCH_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn secondary_idle_watch_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(SECONDARY_IDLE_WATCH_FLAG),
            "secondary_idle_watch must default enabled"
        );

        store.set(SECONDARY_IDLE_WATCH_FLAG, false).unwrap();
        assert!(!store.is_enabled(SECONDARY_IDLE_WATCH_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(SECONDARY_IDLE_WATCH_FLAG));
    }
}
