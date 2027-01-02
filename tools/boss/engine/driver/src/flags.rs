//! Emergency rollback for composer-frame startup detection.
boss_feature_flags::declare_flags! {
    pub const COMPOSER_FRAME_READINESS: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "composer_frame_readiness",
        description: "Recognize Antigravity's empty bordered composer when its shortcut hint is missing. Off restores footer-only initial-brief readiness for new launches.",
        category: "workers",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
}
