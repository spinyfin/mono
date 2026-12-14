// Feature flag `worker_merge_engine_handoff`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the worker merge refusal and engine handoff kill-switch flag.
pub const WORKER_MERGE_ENGINE_HANDOFF_FLAG: &str = "worker_merge_engine_handoff";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 236;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORKER_MERGE_ENGINE_HANDOFF_FLAG,
    description: "Route worker-side PR merges and merge-queue resubmissions through the engine's \
         standing merge-request path. When on, Standard workers are blocked from running direct \
         GitHub merge mutations (`gh pr merge`, GraphQL merge/enqueue/auto-merge/dequeue mutations, \
         and REST PR merge writes), and verified merge-queue CI deliveries hand off to the engine \
         without requiring a worker queue receipt (adopting legacy attempts while respecting \
         withdrawn requests). DEFAULT ON. Kill switch: set false with \
         `bossctl flags set worker_merge_engine_handoff false` to approve worker merge commands \
         again and restore legacy worker requeue instructions and queue-receipt handling at runtime \
         with no code change or DB edit.",
    category: "merge",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::WORKER_MERGE_ENGINE_HANDOFF_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn worker_merge_engine_handoff_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(WORKER_MERGE_ENGINE_HANDOFF_FLAG),
            "worker_merge_engine_handoff must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == WORKER_MERGE_ENGINE_HANDOFF_FLAG)
            .expect("worker_merge_engine_handoff must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "merge");

        store.set(WORKER_MERGE_ENGINE_HANDOFF_FLAG, false).unwrap();
        assert!(!store.is_enabled(WORKER_MERGE_ENGINE_HANDOFF_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(WORKER_MERGE_ENGINE_HANDOFF_FLAG));
    }
}
