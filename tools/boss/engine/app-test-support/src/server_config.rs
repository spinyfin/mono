//! Storage preparation shared by all server adapters.
use boss_work_db::WorkDb;

pub fn prepare_server(work_db: &mut Option<WorkDb>) -> tempfile::TempDir {
    // Copy the storage fixture's immutable, fully migrated schema instead of
    // replaying every migration for every server (480 times in the question
    // matrix alone). Each fixture still owns its own on-disk WAL database.
    // An injected `work_db` is kept so a restart can rebuild ServerState over
    // the same file.
    if work_db.is_none() {
        let (temp, db) = boss_work_db::test_support::open_db();
        *work_db = Some(db);
        temp
    } else {
        tempfile::tempdir().unwrap()
    }
}
