//! Kill switch for the engine-owned perpetual coordinator chat history.

use crate::FeatureFlagSpec;

/// Gates live WorkDb turn archival, startup transcript import, and
/// `CoordinatorChatOperation::FetchHistory` cross-session scroll-back.
pub const COORDINATOR_PERSISTENT_HISTORY_FLAG: &str = "coordinator_persistent_history";

pub const RANK: u32 = 463;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_PERSISTENT_HISTORY_FLAG,
    description: "Archive every coordinator chat turn into WorkDb across resets, rotations and driver switches, \
             import surviving chat-generation and Claude/Codex transcripts on startup, and serve \
             cursor-paginated cross-session history to the chat panel. DEFAULT ON. Disable to stop all \
             new archival and history reads; existing rows remain in state.db.",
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
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(COORDINATOR_PERSISTENT_HISTORY_FLAG));
        store.set(COORDINATOR_PERSISTENT_HISTORY_FLAG, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_PERSISTENT_HISTORY_FLAG));
    }
}
