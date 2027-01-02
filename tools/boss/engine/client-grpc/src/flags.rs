//! Client API emergency switches.
boss_feature_flags::declare_flags! {
    pub const CLIENT_PENDING_WORK: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "client_pending_work",
        category: "client",
        description: "Offer paired phones pending work and ordinary item starts. Off removes the handshake capability and refuses both calls.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 2),
    };
}
