use crate::FeatureFlagSpec;
pub const DRIVER_CLI_ADMISSION_FLAG: &str = "driver_cli_admission";
pub const RANK: u32 = 1010;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DRIVER_CLI_ADMISSION_FLAG,
    description: "Route allocated work around refused driver CLIs and hold pinned rows until admission passes. Disable to restore launch-time-only admission.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
