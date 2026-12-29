use super::*;

fn fixture() -> (tempfile::TempDir, WorkDb, String) {
    let (dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    let chore = crate::test_support::create_test_chore_manual(&db, product.id, "worker stop");
    let execution = crate::test_support::request_manual_execution(&db, &chore.id);
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    (dir, db, execution.id)
}

#[test]
fn deliberate_stop_blocks_readoption_before_and_after_teardown() {
    let (_dir, db, id) = fixture();
    db.mark_execution_stopping(&id, "stale-worker-auto-reap: idle", None)
        .unwrap();
    assert!(
        db.readopt_inferred_terminal_execution(&id, "live hook during teardown", None)
            .is_err()
    );
    db.finish_worker_stop(&id, true).unwrap();
    assert!(db.readopt_inferred_terminal_execution(&id, "late hook", None).is_err());
    assert!(db.mark_execution_orphaned(&id, "pane-death: cause unknown").is_err());
    let execution = db.get_execution(&id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Orphaned);
    assert_eq!(execution.last_error.as_deref(), Some("stale-worker-auto-reap: idle"));
    let conn = db.connect().unwrap();
    let summary: String = conn
        .query_row(
            "SELECT result_summary FROM work_runs WHERE execution_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(summary, "stale-worker-auto-reap: idle");
}

#[test]
fn failed_stop_releases_readoption_guard() {
    let (_dir, db, id) = fixture();
    db.mark_execution_stopping(&id, "idle stop attempt", None).unwrap();
    db.finish_worker_stop(&id, false).unwrap();
    let (restored, _) = db
        .readopt_inferred_terminal_execution(&id, "worker survived failed stop", None)
        .unwrap();
    assert_eq!(restored.status, ExecutionStatus::Running);
    assert!(!db.worker_stop_recorded(&id).unwrap());
}

#[test]
fn falsely_inferred_death_still_readopts() {
    let (_dir, db, id) = fixture();
    db.mark_execution_orphaned(&id, "missing signal").unwrap();
    assert_eq!(
        db.readopt_inferred_terminal_execution(&id, "positive liveness", None)
            .unwrap()
            .0
            .status,
        ExecutionStatus::Running
    );
}

#[test]
fn interrupted_stop_survives_reopen_and_can_only_be_claimed_once() {
    let (_dir, db, id) = fixture();
    db.mark_execution_stopping(&id, "original idle reason", None).unwrap();
    assert!(!db.claim_worker_stop_retry(&id).unwrap());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE execution_worker_stops SET owner = 'previous-engine' WHERE execution_id = ?1",
            [&id],
        )
        .unwrap();
    let path = db.path().to_path_buf();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert_eq!(db.worker_stops_to_retry().unwrap(), vec![id.clone()]);
    assert!(db.claim_worker_stop_retry(&id).unwrap());
    assert!(!db.claim_worker_stop_retry(&id).unwrap());
    assert!(
        db.readopt_inferred_terminal_execution(&id, "restart hook", None)
            .is_err()
    );
    db.finish_worker_stop(&id, true).unwrap();
    assert!(db.worker_stops_to_retry().unwrap().is_empty());
    assert_eq!(
        db.get_execution(&id).unwrap().last_error.as_deref(),
        Some("original idle reason")
    );
}

#[test]
fn migration_upgrades_an_existing_database() {
    let (_dir, db, id) = fixture();
    let path = db.path().to_path_buf();
    db.connect()
        .unwrap()
        .execute_batch(
            "DROP TABLE execution_worker_stops; DELETE FROM schema_migrations WHERE id = '20261229_0431_worker_stops';",
        )
        .unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    db.mark_execution_stopping(&id, "upgraded stop", None).unwrap();
    assert!(db.worker_stop_recorded(&id).unwrap());
}

#[test]
fn unconfirmed_stop_can_retry_in_same_engine_without_losing_reason() {
    let (_dir, db, id) = fixture();
    db.mark_execution_stopping(&id, "first stop reason", None).unwrap();
    assert!(db.worker_stops_to_retry().unwrap().is_empty());
    db.retry_worker_stop(&id).unwrap();
    assert_eq!(db.worker_stops_to_retry().unwrap(), vec![id.clone()]);
    assert!(db.claim_worker_stop_retry(&id).unwrap());
    assert!(!db.claim_worker_stop_retry(&id).unwrap());
    assert!(
        db.readopt_inferred_terminal_execution(&id, "hook while retrying", None)
            .is_err()
    );
    db.finish_worker_stop(&id, true).unwrap();
    db.retry_worker_stop(&id).unwrap();
    assert!(db.worker_stops_to_retry().unwrap().is_empty());
    assert_eq!(
        db.get_execution(&id).unwrap().last_error.as_deref(),
        Some("first stop reason")
    );
}
