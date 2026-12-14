// Feature flag `reconcile_parent_on_active_revision`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Stable key for reconciling a blocked PR parent task back to `in_review`
/// whenever one of its revisions is dispatched or running.
pub const RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG: &str = "reconcile_parent_on_active_revision";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 475;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG,
    description: "Reconcile a blocked PR parent task back to `in_review` when one of its \
         revision tasks is dispatched or running (including after restarting a failed CI-fix \
         revision or dismissing a moot owner question on the parent), so the parent renders in \
         Review / In Revision instead of dropping to Backlog. DEFAULT ON. Kill switch: set false \
         to restore the previous status-reconciliation behaviour immediately \
         (`bossctl flags set reconcile_parent_on_active_revision false`).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn reconcile_parent_on_active_revision_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG),
            "reconcile_parent_on_active_revision must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG)
            .expect("reconcile_parent_on_active_revision must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "completion");

        store.set(RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG, false).unwrap();
        assert!(!store.is_enabled(RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG));
    }
}
