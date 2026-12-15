use crate::FeatureFlagSpec;

pub const COORDINATOR_THREADS_FLAG: &str = "coordinator_threads";
pub const RANK: u32 = 464;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_THREADS_FLAG,
    description: "Enable coordinator thread creation, tagging, backfill, notices, lifecycle, and thread mutations. DEFAULT ON. Turning off hides threads and clears active filters without deleting durable history or thread data.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coordinator_threads_can_be_disabled_at_runtime() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(COORDINATOR_THREADS_FLAG));
        store.set(COORDINATOR_THREADS_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_THREADS_FLAG));
    }
}
