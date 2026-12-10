//! Named migration bookkeeping inside the engine's startup transaction.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction};

pub(super) struct Migration {
    pub id: String,
    // Only the frozen integer history has a version. New entries use None.
    pub legacy_version: Option<u32>,
    pub apply: fn(&Connection) -> Result<()>,
}

/// Static declaration exported by each `src/migrations/<YYYYMMDD_HHMM_name>.rs`
/// module. Per-file migrations never carry an integer `legacy_version`.
#[derive(Clone, Copy)]
pub(super) struct MigrationSpec {
    pub id: &'static str,
    pub apply: fn(&Connection) -> Result<()>,
}

/// Enforce the `YYYYMMDD_HHMM_short_snake_name` UTC naming rule for every
/// non-legacy migration id so malformed or legacy-prefixed ids fail loudly.
pub(super) fn validate_named_migration_id(id: &str) -> Result<()> {
    ensure!(
        !id.starts_with("00000000_0000_"),
        "named database migration id {id:?} must not use the frozen legacy 00000000_0000_ prefix"
    );
    let bytes = id.as_bytes();
    let valid_prefix = bytes.len() > 14
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'_'
        && bytes[9..13].iter().all(u8::is_ascii_digit)
        && bytes[13] == b'_';
    ensure!(
        valid_prefix,
        "named database migration id {id:?} must use UTC YYYYMMDD_HHMM_short_snake_name format"
    );
    let year: u32 = id[0..4].parse().unwrap_or(0);
    let month: u32 = id[4..6].parse().unwrap_or(0);
    let day: u32 = id[6..8].parse().unwrap_or(0);
    let hour: u32 = id[9..11].parse().unwrap_or(0);
    let minute: u32 = id[11..13].parse().unwrap_or(0);
    ensure!(
        year >= 2026 && (1..=12).contains(&month) && (1..=31).contains(&day) && hour <= 23 && minute <= 59,
        "named database migration id {id:?} has an out-of-range UTC timestamp prefix"
    );
    let suffix = &id[14..];
    let valid_suffix = suffix.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && suffix
            .as_bytes()
            .last()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !suffix.contains("__");
    ensure!(
        valid_suffix,
        "named database migration id {id:?} must have a lowercase snake_case suffix after YYYYMMDD_HHMM_"
    );
    Ok(())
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

fn record(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO schema_migrations (id, applied_at) VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        [id],
    )?;
    Ok(())
}

/// The caller commits only after all migrations and startup data succeed.
/// Bootstrap is permitted only when no ledger exists, never on ordinary opens.
pub(super) fn apply(tx: &Transaction<'_>, migrations: &[Migration], legacy: Option<u32>) -> Result<()> {
    let mut known = BTreeMap::new();
    for migration in migrations {
        if migration.legacy_version.is_none() {
            validate_named_migration_id(&migration.id)?;
        }
        ensure!(
            known.insert(migration.id.as_str(), migration).is_none(),
            "duplicate database migration id: {}",
            migration.id
        );
    }
    if let Some(version) = legacy {
        let last = migrations.iter().filter_map(|m| m.legacy_version).max().unwrap_or(0);
        ensure!(
            version <= last,
            "database schema version {version} is newer than this engine's last known integer version {last}; upgrade the engine"
        );
        tx.execute_batch(CREATE_LEDGER)?;
        for migration in known.values() {
            if migration.legacy_version.is_some_and(|v| v <= version) {
                record(tx, &migration.id)?;
            }
        }
        // A pre-ledger binary must reject this DB as unversioned rather than
        // accepting a stale integer and writing against an unfamiliar schema.
        tx.execute("DELETE FROM metadata WHERE key = 'schema_version'", [])?;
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
