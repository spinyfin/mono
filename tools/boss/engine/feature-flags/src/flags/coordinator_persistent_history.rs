// Runtime kill switch for perpetual coordinator chat history persistence,
// startup transcript import, durable media storage, and FetchHistory RPCs.

use crate::FeatureFlagSpec;

/// Stable key for perpetual coordinator chat history archival and pagination.
pub const COORDINATOR_PERSISTENT_HISTORY_FLAG: &str = "coordinator_persistent_history";

/// Debug-pane position: right beside `coordinator_native_chat` (460).
pub const RANK: u32 = 462;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_PERSISTENT_HISTORY_FLAG,
    description: "Archive redacted coordinator chat turns, session boundaries, and durable prompt media in \
         WorkDb across resets/rotations, import existing ACP/Claude/Codex session transcripts on startup, and \
         serve cursor-paginated FetchHistory pages. DEFAULT ON. Kill switch: set off \
         (`bossctl flags set coordinator_persistent_history off`) to stop live WorkDb archival/import and \
         return empty FetchHistory pages immediately without restarting the engine.",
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
    fn coordinator_persistent_history_flag_is_registered_and_defaults_on() {
        let spec = REGISTRY
            .iter()
            .find(|spec| spec.name == COORDINATOR_PERSISTENT_HISTORY_FLAG)
            .expect("coordinator_persistent_history must be in REGISTRY");
        assert!(spec.default_enabled);
        assert_eq!(spec.category, "coordinator");
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(COORDINATOR_PERSISTENT_HISTORY_FLAG));
        store.set(COORDINATOR_PERSISTENT_HISTORY_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_PERSISTENT_HISTORY_FLAG));
    }
}
