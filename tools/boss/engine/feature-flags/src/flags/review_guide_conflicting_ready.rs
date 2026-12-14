// Feature flag `review_guide_conflicting_ready`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the kill switch gating ready-triggered review-guide generation on
/// conflicting open PRs whose conflict resolution is waiting on a human (such
/// as deferred conflicts under `conflict_resolution_deferral`, opted-out
/// maintenance, or stopped conflict remediation).
pub const REVIEW_GUIDE_CONFLICTING_READY_FLAG: &str = "review_guide_conflicting_ready";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 346;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_GUIDE_CONFLICTING_READY_FLAG,
    description: "Generate automatic PR review guides when an open PR has green required checks, \
         a quiet review/revision family, and merge conflicts that Boss is not actively resolving \
         (for example conflicts held by `conflict_resolution_deferral`, opted-out automatic PR \
         maintenance, or stopped conflict remediation). DEFAULT ON. Kill switch: set false with \
         `bossctl flags set review_guide_conflicting_ready false` to restore the previous \
         `mergeable == Clean`-only ready trigger at runtime without restarting the engine.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::REVIEW_GUIDE_CONFLICTING_READY_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn review_guide_conflicting_ready_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(REVIEW_GUIDE_CONFLICTING_READY_FLAG),
            "review_guide_conflicting_ready must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == REVIEW_GUIDE_CONFLICTING_READY_FLAG)
            .expect("review_guide_conflicting_ready must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "completion");

        store.set(REVIEW_GUIDE_CONFLICTING_READY_FLAG, false).unwrap();
        assert!(!store.is_enabled(REVIEW_GUIDE_CONFLICTING_READY_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(REVIEW_GUIDE_CONFLICTING_READY_FLAG));
    }
}
