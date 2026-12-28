// Feature flag `coordinator_structured_handoff`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the structured coordinator shared-facts handoff kill switch.
pub const COORDINATOR_STRUCTURED_HANDOFF_FLAG: &str = "coordinator_structured_handoff";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 480;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_STRUCTURED_HANDOFF_FLAG,
    description: "Store coordinator handoff shared facts as discrete revision-checked rows with \
         passive next-turn delta delivery for facts and v1 carry-over changes, while isolating \
         legacy `boss handoff write` resets to per-instance metadata keys. DEFAULT ON. Kill switch: \
         set false with `bossctl flags set coordinator_structured_handoff false` to restore the \
         single-document v1 handoff immediately using the rollback mirror.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::COORDINATOR_STRUCTURED_HANDOFF_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn coordinator_structured_handoff_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(COORDINATOR_STRUCTURED_HANDOFF_FLAG),
            "coordinator_structured_handoff must default enabled"
        );

        store.set(COORDINATOR_STRUCTURED_HANDOFF_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_STRUCTURED_HANDOFF_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(COORDINATOR_STRUCTURED_HANDOFF_FLAG));
    }
}
