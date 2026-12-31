use crate::FeatureFlagSpec;

pub const ACTIVITY_ACTOR_PICTURES_FLAG: &str = "activity_actor_pictures";
pub const RANK: u32 = 1052;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ACTIVITY_ACTOR_PICTURES_FLAG,
    description: "Send the agents and coordinator behind each Activity entry, shown as small pictures. DEFAULT ON: kill switch.",
    category: "history",
    default_enabled: true,
    capability_id: None,
};
