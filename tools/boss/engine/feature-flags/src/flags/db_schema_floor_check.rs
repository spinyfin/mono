use crate::FeatureFlagSpec;

pub const DB_SCHEMA_FLOOR_CHECK_FLAG: &str = "db_schema_floor_check";
pub const RANK: u32 = 2016;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DB_SCHEMA_FLOOR_CHECK_FLAG,
    description: "Refuse to open an existing work database whose schema_migrations ledger is missing any migration id required by the Boss 1.0.1250 compatibility floor. Off skips the missing-id floor check and runs pending migrations as before (databases without a schema_migrations ledger remain refused). After a refusal the engine is not running: set db_schema_floor_check = false in feature-flags.toml next to the database, then restart.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
