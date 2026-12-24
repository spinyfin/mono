use crate::FeatureFlagSpec;

pub const COORDINATOR_THREAD_FOLLOWUP_CLASSIFIER_FLAG: &str = "coordinator_thread_followup_classifier";
pub const RANK: u32 = 464;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_THREAD_FOLLOWUP_CLASSIFIER_FLAG,
    description: "Run the detached utility-model pass that attaches unlinked owner follow-ups to existing coordinator threads, promotes earlier one-shot turns into follow-up threads, and names new coordinator threads carrying a `seed` title. DEFAULT ON. Turning off stops only these model calls; deterministic thread attribution, history, filtering, and CLI verbs keep working.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn follow_up_classifier_can_be_disabled_at_runtime() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(COORDINATOR_THREAD_FOLLOWUP_CLASSIFIER_FLAG));
        store.set(COORDINATOR_THREAD_FOLLOWUP_CLASSIFIER_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_THREAD_FOLLOWUP_CLASSIFIER_FLAG));
    }
}
