// Consolidated schema captured from boss-v1.0.1550 (1ac2bb0c), the December 2026 compatibility floor.
// Split across two SQL halves so each file stays under the 3000-line limit.
// The independent released-chain golden lives in schema_init tests.
pub(super) const SQL: &str = concat!(
    include_str!("schema_baseline_sql_a.sql"),
    include_str!("schema_baseline_sql_b.sql"),
);
