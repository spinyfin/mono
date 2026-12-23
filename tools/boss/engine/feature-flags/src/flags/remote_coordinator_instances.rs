// Feature flag `remote_coordinator_instances`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the multi-instance remote ACP coordinator kill switch.
pub const REMOTE_COORDINATOR_INSTANCES_FLAG: &str = "remote_coordinator_instances";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 478;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REMOTE_COORDINATOR_INSTANCES_FLAG,
    description: "Allow `CoordinatorRegistry` to lazily spawn and route per-device \
         `device:<device_id>` headless ACP coordinator instances alongside `main`. \
         DEFAULT ON. Kill switch: set false with `bossctl flags set \
         remote_coordinator_instances false` to stop spawning secondary instances and \
         route remote chat requests to `main` when `main` runs on the chat backend.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::REMOTE_COORDINATOR_INSTANCES_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn remote_coordinator_instances_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(REMOTE_COORDINATOR_INSTANCES_FLAG),
            "remote_coordinator_instances must default enabled"
        );

        store.set(REMOTE_COORDINATOR_INSTANCES_FLAG, false).unwrap();
        assert!(!store.is_enabled(REMOTE_COORDINATOR_INSTANCES_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(REMOTE_COORDINATOR_INSTANCES_FLAG));
    }
}
