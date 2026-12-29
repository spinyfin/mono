use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "observed_turn_end_confirmation",
    description: "Report an interrupted turn as ended only when the driver recorded it or its pane shows it. Off lets the timeout that unsticks a silent worker count as proof.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
