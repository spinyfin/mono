use crate::FeatureFlagSpec;

/// Key of the coordinator send idempotency payload-check kill switch.
pub const COORDINATOR_SEND_IDEMPOTENCY_FLAG: &str = "coordinator_send_idempotency";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 479;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_SEND_IDEMPOTENCY_FLAG,
    description: "Refuse a reused coordinator client_message_id when the retry \
         payload does not match the accepted send. DEFAULT ON. Kill switch: set \
         false with `bossctl flags set coordinator_send_idempotency false` to \
         restore per-generation deduplication and accept-duplicate behaviour (identical and \
         conflicting retries both return Ok).",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::COORDINATOR_SEND_IDEMPOTENCY_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn coordinator_send_idempotency_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(COORDINATOR_SEND_IDEMPOTENCY_FLAG),
            "coordinator_send_idempotency must default enabled"
        );

        store.set(COORDINATOR_SEND_IDEMPOTENCY_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_SEND_IDEMPOTENCY_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(COORDINATOR_SEND_IDEMPOTENCY_FLAG));
    }
}
