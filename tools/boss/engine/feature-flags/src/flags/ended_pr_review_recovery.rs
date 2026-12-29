// Feature flag `ended_pr_review_recovery`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Kill switch for quiet pre-merge review retirement when a PR has already
/// ended, and for the merge poller's extra blocked-card watch lists that
/// finish those cards on merge.
pub const ENDED_PR_REVIEW_RECOVERY_FLAG: &str = "ended_pr_review_recovery";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ENDED_PR_REVIEW_RECOVERY_FLAG,
    description: "When a pre-merge review cannot start because its pull request has already \
         merged or closed, retire that review quietly instead of blocking the card, and watch \
         blocked cards so a merged PR still finishes them. DEFAULT ON. Kill switch: set false \
         with `bossctl flags set ended_pr_review_recovery false` to restore the previous \
         behaviour (late reviews fail to start with workspace_positioning_refused; extra \
         blocked-card merge probes stay off).",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::ENDED_PR_REVIEW_RECOVERY_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn ended_pr_review_recovery_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(ENDED_PR_REVIEW_RECOVERY_FLAG),
            "ended_pr_review_recovery must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == ENDED_PR_REVIEW_RECOVERY_FLAG)
            .expect("ended_pr_review_recovery must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "completion");

        store.set(ENDED_PR_REVIEW_RECOVERY_FLAG, false).unwrap();
        assert!(!store.is_enabled(ENDED_PR_REVIEW_RECOVERY_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(ENDED_PR_REVIEW_RECOVERY_FLAG));
    }
}
