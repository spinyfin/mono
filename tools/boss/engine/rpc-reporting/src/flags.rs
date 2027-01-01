//! Typed kill switches owned by the reporting RPC crate.

use boss_feature_flags::{FlagDate, KillSwitch};

boss_feature_flags::declare_flags! {
    pub const ACTIVITY_ACTOR_PICTURES: KillSwitch = KillSwitch {
        name: "activity_actor_pictures",
        category: "history",
        description: "Send the agents and coordinator behind each Activity entry, shown as small pictures. DEFAULT ON: kill switch.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2026, 12, 31),
    };
}
