//! An immutable, migrated schema for independent storage test fixtures.
use std::{
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, backup};
use tempfile::TempDir;

use crate::WorkDb;

static TEMPLATE: LazyLock<TempDir> = LazyLock::new(|| {
    let directory = TempDir::new().unwrap();
    // Use production startup, including every migration and runtime seed.
    // Closing the only connection checkpoints WAL before anyone copies it.
    let db = WorkDb::open_and_migrate(directory.path().join("schema.db")).unwrap();
    drop(db);
    directory
});

/// Open a fixture using the migrated schema template for new files and memory.
/// Existing databases and journal files always take the normal migration path.
#[doc(hidden)]
pub fn open_with_cached_schema(path: PathBuf) -> Result<WorkDb> {
    if path == Path::new(":memory:") {
        return open_memory_db();
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create work db directory {}", parent.display()))?;
    }
    if seed_new_file_db(&path) {
        return WorkDb::open_writer(path);
    }
    WorkDb::open_and_migrate(path)
}

pub(super) fn copy_to(path: &Path) {
    std::fs::copy(TEMPLATE.path().join("schema.db"), path).unwrap();
}

#[cfg(test)]
const FAST_SEED_PRAGMAS: &str =
    "PRAGMA foreign_keys = ON; PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; PRAGMA temp_store = MEMORY;";

/// Copy the migrated schema template to `path` and run `seed` on a raw
/// connection without `WorkDb`'s per-row diagnostic observers or WAL commits.
/// When `restore_wal` is true, switches `path` back to `WAL` before closing
/// so `WorkDb::open_existing` attaches to a clean WAL database identical to
/// `open_db()`.
#[cfg(test)]
pub(crate) fn seed_from_template(path: &Path, restore_wal: bool, seed: impl FnOnce(&Connection)) {
    copy_to(path);
    seed_existing_raw(path, restore_wal, seed);
}

/// Run bulk fixture setup on an unattached database file in memory-journal
/// mode, optionally restoring `WAL` before closing. No other connection may be
/// attached to `path` while this runs.
#[cfg(test)]
pub(crate) fn seed_existing_raw(path: &Path, restore_wal: bool, seed: impl FnOnce(&Connection)) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(FAST_SEED_PRAGMAS).unwrap();
    seed(&conn);
    if restore_wal {
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal", "restoring WAL journal mode after raw fixture seed");
    }
}

/// Open an isolated WAL `WorkDb` seeded on a raw connection from the cached
/// schema template. The returned `WorkDb` has a cold page cache, normal WAL
/// and `synchronous = NORMAL` settings, and full diagnostic observers enabled
/// for the measured interval.
#[cfg(test)]
pub(crate) fn open_seeded_wal_db(seed: impl FnOnce(&Connection)) -> (TempDir, WorkDb) {
    crate::test_support::install_peak_memory_report();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("state.db");
    seed_from_template(&path, true, seed);
    let db = WorkDb::open_existing(path).unwrap();
    (dir, db)
}

/// Give a database file that does not exist yet the migrated schema, so
/// opening it replays no migrations. Returns false, leaving the path alone,
/// whenever startup has to see what is there instead: a database, a leftover
/// journal, or a location the copy could not be written to.
pub(crate) fn seed_new_file_db(path: &Path) -> bool {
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

pub(crate) fn open_memory_db() -> Result<WorkDb> {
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
    fn production_open_and_cached_fixtures_share_schema_and_reopen_data() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("production/state.db");
        let production = WorkDb::open(path.clone()).unwrap();
        let memory = WorkDb::open(":memory:".into()).unwrap();
        let cached = open_with_cached_schema(":memory:".into()).unwrap();
        let schema = schema_and_ledger(&production.connect().unwrap());
        assert_eq!(schema, schema_and_ledger(&memory.connect().unwrap()));
        assert_eq!(schema, schema_and_ledger(&cached.connect().unwrap()));
        production.set_metadata("retained-on-startup", "yes").unwrap();
        drop(production);
        let reopened = WorkDb::open(path).unwrap();
        assert_eq!(
            reopened.get_metadata("retained-on-startup").unwrap().as_deref(),
            Some("yes")
        );
    }

    #[test]
    fn file_fixtures_keep_wal_constraints_and_independent_state() {
        let (first_dir, first) = crate::test_support::open_db();
        let (_second_dir, second) = crate::test_support::open_db();
        first.set_metadata("fixture-only", "first").unwrap();
        assert_eq!(second.get_metadata("fixture-only").unwrap(), None);
        let connection = first.connect().unwrap();
        let journal: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        let error = connection.execute("INSERT INTO projects (id, product_id, name, slug, status, priority, created_at, updated_at) VALUES ('orphan', 'missing', 'orphan', 'orphan', 'planned', 'medium', '1', '1')", []).unwrap_err();
        let rusqlite::Error::SqliteFailure(code, _) = error else {
            panic!("expected foreign key violation: {error}");
        };
        assert_eq!(code.extended_code, rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY);
        drop(connection);
        drop(first);
        let reopened = WorkDb::open_existing(first_dir.path().join("state.db")).unwrap();
        assert_eq!(reopened.get_metadata("fixture-only").unwrap().as_deref(), Some("first"));
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Every schema object's definition, then every applied migration id.
    fn schema_and_ledger(connection: &Connection) -> Vec<String> {
        connection
            .prepare(
                "SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master
                 UNION ALL
                 SELECT 'migration ' || id FROM schema_migrations
                 ORDER BY 1",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn opening_a_new_file_starts_from_the_migrated_schema_and_reopening_runs_startup() {
        let dir = TempDir::new().unwrap();
        // A parent that does not exist yet is still created by `open`.
        let path = dir.path().join("nested/state.db");
        let first = open_with_cached_schema(path.clone()).unwrap();
        let second = open_with_cached_schema(dir.path().join("other.db")).unwrap();
        assert_eq!(first.path(), path);
        first.set_metadata("fixture-only", "first").unwrap();
        assert_eq!(second.get_metadata("fixture-only").unwrap(), None);
        let connection = first.connect().unwrap();
        let journal: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        let foreign_keys: bool = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert!(foreign_keys);
        // The copy is what startup builds: the same schema objects and the
        // same migration ledger as a database that was started cold.
        let cold = WorkDb::open_in_memory().unwrap();
        assert!(!schema_and_ledger(&connection).is_empty());
        assert_eq!(
            schema_and_ledger(&connection),
            schema_and_ledger(&cold.connect().unwrap())
        );
        drop(connection);
        drop(first);
        assert_eq!(
            names_in(path.parent().unwrap()),
            ["state.db"],
            "no staging copy is left beside it"
        );
        // The file exists now, so this open is real startup over the same data.
        let reopened = open_with_cached_schema(path).unwrap();
        assert_eq!(reopened.get_metadata("fixture-only").unwrap().as_deref(), Some("first"));
    }

    #[test]
    fn a_path_that_already_holds_something_is_left_for_real_startup() {
        let dir = TempDir::new().unwrap();
        // An empty file is an empty database, which startup has to build.
        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert!(!seed_new_file_db(&empty));
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0, "the file is not replaced");
        let db = open_with_cached_schema(empty).unwrap();
        assert!(!schema_and_ledger(&db.connect().unwrap()).is_empty());
        // A journal without its database is startup's to interpret, too.
        for suffix in ["-wal", "-shm", "-journal"] {
            let orphan = dir.path().join(format!("orphan{suffix}.db"));
            let journal = dir.path().join(format!("orphan{suffix}.db{suffix}"));
            std::fs::write(&journal, b"").unwrap();
            assert!(!seed_new_file_db(&orphan), "{suffix}");
            assert!(!orphan.exists(), "{suffix}");
        }
        // Nowhere to write the copy: `open` falls through and reports it.
        assert!(!seed_new_file_db(&dir.path().join("missing/state.db")));
    }

    #[test]
    fn openers_racing_on_one_new_path_seed_it_once_and_all_see_a_whole_database() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        let seeded: usize = std::thread::scope(|scope| {
            let racers: Vec<_> = (0..16).map(|_| scope.spawn(|| seed_new_file_db(&path))).collect();
            racers.into_iter().map(|racer| usize::from(racer.join().unwrap())).sum()
        });
        assert_eq!(seeded, 1);
        assert_eq!(names_in(dir.path()), ["state.db"]);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            std::fs::read(TEMPLATE.path().join("schema.db")).unwrap()
        );

        let shared = dir.path().join("shared.db");
        std::thread::scope(|scope| {
            let openers: Vec<_> = (0..4)
                .map(|n| {
                    let shared = &shared;
                    scope.spawn(move || {
                        let db = open_with_cached_schema(shared.clone()).unwrap();
                        db.set_metadata(&format!("opener-{n}"), "seen").unwrap();
                    })
                })
                .collect();
            for opener in openers {
                opener.join().unwrap();
            }
        });
        let db = open_with_cached_schema(shared).unwrap();
        for n in 0..4 {
            assert_eq!(
                db.get_metadata(&format!("opener-{n}")).unwrap().as_deref(),
                Some("seen")
            );
        }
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

    #[test]
    fn raw_seeded_wal_fixtures_preserve_wal_foreign_keys_and_isolation() {
        let (_first_dir, first) = open_seeded_wal_db(|conn| {
            conn.execute("INSERT INTO metadata(key, value) VALUES ('seeded', 'first')", [])
                .unwrap();
        });
        let (_second_dir, second) = open_seeded_wal_db(|conn| {
            conn.execute("INSERT INTO metadata(key, value) VALUES ('seeded', 'second')", [])
                .unwrap();
        });
        assert_eq!(first.get_metadata("seeded").unwrap().as_deref(), Some("first"));
        assert_eq!(second.get_metadata("seeded").unwrap().as_deref(), Some("second"));
        let conn = first.connect().unwrap();
        let journal: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        let fk: bool = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(journal, "wal");
        assert!(fk);
    }
}
