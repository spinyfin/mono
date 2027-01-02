//! Runtime rollback for launches that fail before the brief paste starts.
boss_feature_flags::declare_flags! {
    pub const PRE_BRIEF_LAUNCH_RETRY: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "pre_brief_launch_retry",
        description: "Retry a stopped worker launch only when the launcher proves no brief paste was attempted, using the existing pre-start counter and backoff. Off restores terminal spawn failures.",
        category: "workers",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
}
