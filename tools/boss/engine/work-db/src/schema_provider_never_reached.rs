//! Confirmed evidence that a run never reached its model provider.
//!
//! `work_runs.provider_never_reached` is 0 until a spawn path records that
//! the worker process was never launched. Historical rows stay 0: absence
//! of the mark is unknown, not proof the provider was reached.

use super::{Connection, Result};
use crate::schema_init::table_has_column;

pub(crate) const MIGRATION_ID: &str = "20261223_2215_provider_never_reached";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "work_runs", "provider_never_reached")? {
        conn.execute_batch("ALTER TABLE work_runs ADD COLUMN provider_never_reached INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}
