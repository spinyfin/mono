use crate::FeatureFlagSpec;

/// Kill switch for the coordinator replacement recovery path: freezing the
/// retiring chat generation, withdrawing queued prompts, and persisting a
/// sanitized recovery brief before teardown.
pub const COORDINATOR_REPLACEMENT_RECOVERY_FLAG: &str = "coordinator_replacement_recovery";

pub const RANK: u32 = 463;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_REPLACEMENT_RECOVERY_FLAG,
    description: "Prepare coordinator replacement safely: freeze the retiring chat generation, withdraw queued prompts, and persist sanitized recovery context before teardown. Disable to restore the previous forced-reset behavior immediately; routing flags are unchanged.",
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
    fn coordinator_replacement_recovery_defaults_on_and_can_be_disabled() {
        let spec = REGISTRY
            .iter()
            .find(|spec| spec.name == COORDINATOR_REPLACEMENT_RECOVERY_FLAG)
            .expect("coordinator_replacement_recovery must be registered");
        assert!(spec.default_enabled);

        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(COORDINATOR_REPLACEMENT_RECOVERY_FLAG));
        store.set(COORDINATOR_REPLACEMENT_RECOVERY_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_REPLACEMENT_RECOVERY_FLAG));
    }
}
