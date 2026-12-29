//! Storage and runtime configuration owned by the test-only fixture crate.
use boss_engine_runtime::config::RuntimeConfig;
use boss_engine_runtime::run_cost::RunCostCapture;
use boss_work_db::WorkDb;
use std::sync::Arc;

pub fn prepare_server(
    work_db: &mut Option<WorkDb>,
    run_cost_capture: &mut Option<Arc<RunCostCapture>>,
) -> (Arc<RuntimeConfig>, tempfile::TempDir) {
    run_cost_capture.get_or_insert_with(|| Arc::new(boss_engine_runtime::run_cost::RunCostCapture::new()));
    // Copy the storage fixture's immutable, fully migrated schema instead of
    // replaying every migration for every server (480 times in the question
    // matrix alone). Each fixture still owns its own on-disk WAL database.
    // An injected `work_db` is kept so a restart can rebuild ServerState over
    // the same file.
    let temp = if work_db.is_none() {
        let (temp, db) = boss_work_db::test_support::open_db();
        *work_db = Some(db);
        temp
    } else {
        tempfile::tempdir().unwrap()
    };
    let cfg = config_at(temp.path());
    (cfg, temp)
}

pub fn config_at(path: &std::path::Path) -> Arc<RuntimeConfig> {
    Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(path.to_path_buf())
            .db_path(path.join("state.db"))
            .build(),
        None,
    ))
}
