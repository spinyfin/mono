// Feature flag `ordinary_revision_skip_mergeability_gate`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the kill switch allowing ordinary (non-conflict) revisions to
/// complete once their change is published on the PR, regardless of GitHub's
/// mergeability status.
pub const ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG: &str = "ordinary_revision_skip_mergeability_gate";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 347;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG,
    description: "Allow ordinary (non-conflict) revisions to finish once their change is \
         published on the PR, without failing or retrying on GitHub mergeability (CONFLICTING, \
         UNKNOWN, probe failure, or timeout). Publication is still required: a moved PR head, \
         metadata change, merge-queue, or explicit no-changes-needed. Conflict-resolution \
         revisions still require verified mergeability. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set ordinary_revision_skip_mergeability_gate false` to restore the \
         previous mergeability gate on all revisions.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn ordinary_revision_skip_mergeability_gate_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG),
            "ordinary_revision_skip_mergeability_gate must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG)
            .expect("ordinary_revision_skip_mergeability_gate must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "completion");

        store.set(ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG, false).unwrap();
        assert!(!store.is_enabled(ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG));
    }
}
