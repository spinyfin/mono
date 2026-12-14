use crate::FeatureFlagSpec;

pub const DRIVER_SHORT_WINDOW_PACING_FLAG: &str = "driver_short_window_pacing";
pub const RANK: u32 = 1020;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DRIVER_SHORT_WINDOW_PACING_FLAG,
    description: "Cap concurrent workers from short-window quota usage so bursts wait \
         instead of exhausting the window. DEFAULT ON. Kill switch: set false to skip \
         recording short-window observations and skip pacing at claim, launch, and \
         availability, restoring pre-pacing admission.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
