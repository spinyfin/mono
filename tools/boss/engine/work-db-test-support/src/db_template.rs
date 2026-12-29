//! Cached, migrated database template for independent storage test fixtures.

use std::{
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use boss_work_db::WorkDb;
use rusqlite::{Connection, OpenFlags, backup};
use tempfile::TempDir;

static TEMPLATE: LazyLock<TempDir> = LazyLock::new(|| {
    let directory = TempDir::new().unwrap();
    // Production `WorkDb::open` runs real startup, including WAL mode, every
    // migration, views, and runtime seeds (`ensure_local_host`). Dropping the
    // handle closes its only connection and checkpoints WAL before any test
    // copies the file.
    let db = WorkDb::open(directory.path().join("schema.db")).unwrap();
    drop(db);
    directory
});

/// Open a fixture using the migrated schema template for new files and memory.
/// Existing databases and journal files always take the normal migration path.
pub fn open_with_cached_schema(path: PathBuf) -> Result<WorkDb> {
    if path == Path::new(":memory:") {
        return open_memory_db();
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create work db directory {}", parent.display()))?;
    }
    if seed_new_file_db(&path) {
        return WorkDb::open_existing(path);
    }
    WorkDb::open(path)
}

/// Open an independent file-backed [`WorkDb`] copied from the cached migrated
/// template.
///
/// The returned [`TempDir`] must stay alive for the lifetime of the [`WorkDb`].
pub fn open_db() -> (TempDir, WorkDb) {
    crate::install_peak_memory_report();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("state.db");
    std::fs::copy(TEMPLATE.path().join("schema.db"), &path).unwrap();
    let db = WorkDb::open_existing(path).unwrap();
    (dir, db)
}

/// Give a database file that does not exist yet the migrated schema, so
/// opening it replays no migrations. Returns false, leaving the path alone,
/// whenever startup has to see what is there instead: a database, a leftover
/// journal, or a location the copy could not be written to.
fn seed_new_file_db(path: &Path) -> bool {
    let beside = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let present = |path: PathBuf| path.symlink_metadata().is_ok();
    if present(path.to_path_buf()) || ["-wal", "-shm", "-journal"].into_iter().any(|s| present(beside(s))) {
        return false;
    }
    static NEXT_STAGING_ID: AtomicU64 = AtomicU64::new(0);
    let staged = beside(&format!(
        ".seed-{}-{}",
        std::process::id(),
        NEXT_STAGING_ID.fetch_add(1, Ordering::Relaxed)
    ));
    // Linking never replaces a file, and the copy is complete before it is
    // linked: of two openers racing on one new path exactly one seeds it, and
    // the other runs startup against a whole database.
    let seeded = std::fs::copy(TEMPLATE.path().join("schema.db"), &staged)
        .and_then(|_| std::fs::hard_link(&staged, path))
        .is_ok();
    let _ = std::fs::remove_file(&staged);
    seeded
}

fn open_memory_db() -> Result<WorkDb> {
    let db = WorkDb::empty_in_memory()?;
    // Each caller gets its own read-only source connection, so copying the
    // template does not serialize otherwise independent tests on a mutex.
    let source = Connection::open_with_flags(TEMPLATE.path().join("schema.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut destination = db.connect()?;
    let copy = backup::Backup::new(&source, &mut destination)?;
    anyhow::ensure!(copy.step(-1)? == backup::StepResult::Done, "copy test schema");
    drop(copy);
    drop(destination);
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_fixtures_keep_wal_constraints_and_independent_state() {
        let (first_dir, first) = open_db();
        let (_second_dir, second) = open_db();

        first.set_metadata("fixture-only", "first").unwrap();
        assert_eq!(second.get_metadata("fixture-only").unwrap(), None);

        let connection = first.connect().unwrap();
        let journal: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");

        let error = connection
            .execute(
                "INSERT INTO projects (id, product_id, name, slug, status, priority, created_at, updated_at) \
                 VALUES ('orphan', 'missing', 'orphan', 'orphan', 'planned', 'medium', '1', '1')",
                [],
            )
            .unwrap_err();
        let rusqlite::Error::SqliteFailure(code, _) = error else {
            panic!("expected foreign key violation: {error}");
        };
        assert_eq!(code.extended_code, rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY);

        drop(connection);
        drop(first);

        let reopened = WorkDb::open_existing(first_dir.path().join("state.db")).unwrap();
        assert_eq!(reopened.get_metadata("fixture-only").unwrap().as_deref(), Some("first"));
    }

    #[test]
    fn memory_fixtures_keep_shared_connections_without_sharing_test_state() {
        let first = open_with_cached_schema(":memory:".into()).unwrap();
        let second = open_with_cached_schema(":memory:".into()).unwrap();
        assert!(first.is_in_memory());
        first.set_metadata("fixture-only", "first").unwrap();
        assert_eq!(second.get_metadata("fixture-only").unwrap(), None);
        let reader = first.connect_new().unwrap();
        let value: String = reader
            .query_row("SELECT value FROM metadata WHERE key = 'fixture-only'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(value, "first");
        let foreign_keys: bool = reader.query_row("PRAGMA foreign_keys", [], |row| row.get(0)).unwrap();
        assert!(foreign_keys);
        drop(reader);
        first.init().unwrap();
        assert_eq!(first.get_metadata("fixture-only").unwrap().as_deref(), Some("first"));
    }
}
