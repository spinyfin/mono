//! Cached, migrated database template for independent storage test fixtures.

use std::sync::LazyLock;

use boss_work_db::WorkDb;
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

/// Open an independent file-backed [`WorkDb`] copied from the cached migrated
/// template.
///
/// The returned [`TempDir`] must stay alive for the lifetime of the [`WorkDb`].
pub fn open_db() -> (TempDir, WorkDb) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("state.db");
    std::fs::copy(TEMPLATE.path().join("schema.db"), &path).unwrap();
    let db = WorkDb::open_existing(path).unwrap();
    (dir, db)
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
}
