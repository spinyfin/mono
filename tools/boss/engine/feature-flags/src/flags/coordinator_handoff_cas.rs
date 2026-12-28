// Feature flag `coordinator_handoff_cas`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the compare-and-swap and sibling-delta handoff kill switch.
pub const COORDINATOR_HANDOFF_CAS_FLAG: &str = "coordinator_handoff_cas";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 479;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_HANDOFF_CAS_FLAG,
    description: "Enforce `expected_write_id` compare-and-swap on `SetCoordinatorHandoff` \
         and attach `[Boss handoff update]` delta notices to a chat sibling coordinator's \
         next operator input when `write_id` advances (notices are not sent to terminal \
         sessions). DEFAULT ON. Kill switch: set false with `bossctl flags set \
         coordinator_handoff_cas false` to restore unconditional single-writer handoff \
         writes immediately.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::COORDINATOR_HANDOFF_CAS_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn coordinator_handoff_cas_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(COORDINATOR_HANDOFF_CAS_FLAG),
            "coordinator_handoff_cas must default enabled"
        );

        store.set(COORDINATOR_HANDOFF_CAS_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_HANDOFF_CAS_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(COORDINATOR_HANDOFF_CAS_FLAG));
    }
}
