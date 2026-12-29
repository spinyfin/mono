//! Named migration bookkeeping inside the engine's startup transaction.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction};

pub(super) struct Migration {
    pub id: String,
    pub apply: fn(&Connection) -> Result<()>,
}

pub(super) const CREATE_LEDGER: &str = "CREATE TABLE schema_migrations (
    id TEXT PRIMARY KEY NOT NULL,
    applied_at TEXT NOT NULL
)";

pub(super) fn applied(conn: &Connection) -> Result<BTreeSet<String>> {
    Ok(conn
        .prepare("SELECT id FROM schema_migrations ORDER BY id")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn record(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO schema_migrations (id, applied_at) VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        [id],
    )?;
    Ok(())
}

/// The caller commits only after all migrations and startup data succeed.
/// The opener records floor ids on a fresh database, or refuses one below the floor;
/// this never seeds from an integer schema version.
pub(super) fn apply(tx: &Transaction<'_>, migrations: &[Migration]) -> Result<()> {
    let mut known = BTreeMap::new();
    for migration in migrations {
        ensure!(
            known.insert(migration.id.as_str(), migration).is_none(),
            "duplicate database migration id: {}",
            migration.id
        );
    }
    let applied = applied(tx)?;
    let unknown: Vec<_> = applied.iter().filter(|id| !known.contains_key(id.as_str())).collect();
    ensure!(
        unknown.is_empty(),
        "database has applied migrations unknown to this engine: {unknown:?}; the database is newer than this binary; upgrade the engine"
    );
    for migration in known.values() {
        if !applied.contains(&migration.id) {
            (migration.apply)(tx).with_context(|| format!("applying database migration {}", migration.id))?;
            record(tx, &migration.id)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "schema_migration_tests.rs"]
mod tests;
