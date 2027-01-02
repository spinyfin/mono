//! Runtime kill switches owned by the merge poller.

boss_feature_flags::declare_flags! {
    /// Retry a failed GitHub merge-queue construction once before repairing.
    pub const MERGE_QUEUE_REQUEUE_AFTER_FAILURE: boss_feature_flags::KillSwitch =
        boss_feature_flags::KillSwitch {
            name: "merge_queue_requeue_after_failure",
            category: "ci",
            description: "After a PR is removed from GitHub's merge queue for failed checks, submit the same head once more before starting an automatic CI repair. A second failure of that head goes straight to repair with evidence from both queue constructions. DEFAULT ON: set false to restore repair-on-first-failure.",
            default_enabled: true,
            capability_id: None,
            added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
        };
}
