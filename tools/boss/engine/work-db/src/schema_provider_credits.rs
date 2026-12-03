//! Storage for provider credits as a usage unit of their own.
//!
//! `run_provider_credits` holds one row per run, session, turn and portion,
//! with the unit and the provider record each amount came from. `work_runs`
//! gains a nullable headline amount, its unit and how it was assembled. All of
//! it is NULL for a run with no credits: existing rows stay unknown, and a
//! credit-only run leaves every token column NULL rather than zero. Nothing in
//! this schema converts credits to tokens or dollars.

use super::{Connection, Result};
use crate::schema_init::table_has_column;

pub(crate) const MIGRATION_ID: &str = "20261203_1612_provider_credits";

const RUN_COLUMNS: [(&str, &str); 3] = [
    ("provider_credits", "REAL"),
    ("provider_credit_unit", "TEXT"),
    ("provider_credit_provenance", "TEXT"),
];

// `turn_id = ''` is the session's cumulative figure. A row is replaced by
// writing the same (run, session, turn, portion) key again; the amount is never
// part of the key because one charge appears with different float spellings.
const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS run_provider_credits (
    run_id      TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
    session_id  TEXT NOT NULL CHECK (session_id <> ''),
    turn_id     TEXT NOT NULL DEFAULT '',
    portion     TEXT NOT NULL CHECK (portion IN ('main', 'auxiliary', 'delegated')),
    amount      REAL NOT NULL CHECK (amount >= 0),
    unit        TEXT NOT NULL,
    source      TEXT NOT NULL,
    cli_version TEXT,
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (run_id, session_id, turn_id, portion)
) WITHOUT ROWID";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    for (column, kind) in RUN_COLUMNS {
        if !table_has_column(conn, "work_runs", column)? {
            conn.execute_batch(&format!("ALTER TABLE work_runs ADD COLUMN {column} {kind}"))?;
        }
    }
    conn.execute_batch(CREATE_TABLE)?;
    Ok(())
}
