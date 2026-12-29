//! Durable record of which history sources were fully imported, so the
//! startup import can skip the ones that have not changed since.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::params;

use crate::WorkDb;

#[work_db_boundary::instrument]
impl WorkDb {
    /// `source_key` to fingerprint for every fully imported history source.
    pub fn coordinator_history_import_markers(&self) -> Result<HashMap<String, String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare("SELECT source_key, fingerprint FROM coordinator_history_import_sources")?;
        Ok(stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Record that the source `source_key` was fully imported while it looked
    /// like `fingerprint`.
    pub fn record_coordinator_history_import_marker(&self, source_key: &str, fingerprint: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO coordinator_history_import_sources (source_key, fingerprint, imported_at)
             VALUES (?1, ?2, CAST(strftime('%s','now') AS INTEGER))
             ON CONFLICT(source_key) DO UPDATE SET
                 fingerprint = excluded.fingerprint, imported_at = excluded.imported_at",
            params![source_key, fingerprint],
        )?;
        Ok(())
    }
}
