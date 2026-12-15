// Feature flag `engine_upgrade_handoff_gate`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the app-driven engine upgrade handoff gate flag.
pub const ENGINE_UPGRADE_HANDOFF_GATE_FLAG: &str = "engine_upgrade_handoff_gate";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ENGINE_UPGRADE_HANDOFF_GATE_FLAG,
    description: "Make app-driven engine upgrade and restart handoffs atomic with respect to CLI \
         auto-start: the macOS app holds a bounded-lifetime locked handoff marker across old-engine \
         shutdown and replacement launch, CLI auto-start waits for the replacement socket instead \
         of spawning a competing standalone engine, and standalone engine startup defers while a \
         foreign app handoff is active. DEFAULT ON. Kill switch: set false with `bossctl flags set \
         engine_upgrade_handoff_gate false` to restore pre-handoff auto-start behaviour at runtime.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::ENGINE_UPGRADE_HANDOFF_GATE_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn engine_upgrade_handoff_gate_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(ENGINE_UPGRADE_HANDOFF_GATE_FLAG),
            "engine_upgrade_handoff_gate must default enabled"
        );

        store.set(ENGINE_UPGRADE_HANDOFF_GATE_FLAG, false).unwrap();
        assert!(!store.is_enabled(ENGINE_UPGRADE_HANDOFF_GATE_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(ENGINE_UPGRADE_HANDOFF_GATE_FLAG));
    }
}
