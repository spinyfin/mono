//! Runtime kill switches owned by the merge-priority label reconciler.

boss_feature_flags::declare_flags! {
    pub const WORK_PRIORITY_LABELS: boss_feature_flags::KillSwitch =
        boss_feature_flags::KillSwitch {
            name: "work_priority_labels",
            category: "ci",
            description: "Maintain high-priority and critical-priority PR labels from work priority. DEFAULT ON. Turning off removes tracked labels on the next reconciliation pass.",
            default_enabled: true,
            capability_id: None,
            added_on: boss_feature_flags::FlagDate::new(2027, 1, 2),
        };

    /// Run the GitHub label sync that raises a PR's CI priority at merge time.
    pub const MERGE_PRIORITY_LABELS: boss_feature_flags::KillSwitch =
        boss_feature_flags::KillSwitch {
            name: "merge_priority_labels",
            category: "ci",
            description: "Add and maintain the `merge-requested` GitHub PR label that runs a PR's CI at merge-queue priority while a merge request is active. DEFAULT ON: set false to stop adding labels and stop the poller from reconciling them; labels already tracked in the database are still removed.",
            default_enabled: true,
            capability_id: None,
            added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
        };
}
