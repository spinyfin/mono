use super::*;
use crate::test_support::{create_ready_chore_execution, create_test_chore_manual, create_test_product};

fn active_run(db: &WorkDb, driver: &str) -> (String, String) {
    let product = create_test_product(db);
    let task = create_test_chore_manual(db, product.id, "run settlement");
    let execution = create_ready_chore_execution(db, task.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET started_at = '100', created_at = '100' WHERE id = ?1",
            params![run.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET driver = ?2 WHERE id = ?1",
            params![execution.id, driver],
        )
        .unwrap();
    (execution.id, run.id)
}

#[test]
fn redundant_execution_closes_run_atomically_and_preserves_history() {
    let db = WorkDb::open_in_memory().unwrap();
    let (execution, run) = active_run(&db, "codex");
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_run_close BEFORE UPDATE OF finished_at ON work_runs
        BEGIN SELECT RAISE(ABORT, 'injected run closure failure'); END;",
        )
        .unwrap();
    assert!(
        db.mark_execution_redundant(&execution)
            .unwrap_err()
            .to_string()
            .contains("injected run closure failure")
    );
    assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Running);
    assert!(db.list_runs(&execution).unwrap()[0].finished_at.is_none());
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_run_close")
        .unwrap();
    db.mark_execution_redundant(&execution).unwrap();
    let closed = db.list_runs(&execution).unwrap().remove(0);
    assert_eq!(closed.id, run);
    assert_eq!(closed.status, "abandoned");
    assert_eq!(closed.started_at.as_deref(), Some("100"));
    assert_eq!(closed.finished_at, db.get_execution(&execution).unwrap().finished_at);
    assert!(closed.finished_at.is_some());
    db.mark_execution_redundant(&execution).unwrap();
    assert_eq!(closed.finished_at, db.list_runs(&execution).unwrap()[0].finished_at);
}

#[test]
fn repair_preserves_outcomes_and_times_and_reports_each_driver_once() {
    let db = WorkDb::open_in_memory().unwrap();
    let mut stale = Vec::new();
    for (driver, status) in [
        ("claude", "failed"),
        ("codex", "completed"),
        ("grok", "orphaned"),
        ("agy", "cancelled"),
        ("claude", "abandoned"),
    ] {
        let (execution, run) = active_run(&db, driver);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = ?2, finished_at = '200' WHERE id = ?1",
                params![execution, status],
            )
            .unwrap();
        stale.push((execution, run, status));
    }
    let (live, _) = active_run(&db, "codex");
    let (undated, _) = active_run(&db, "grok");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'orphaned' WHERE id = ?1",
            [&undated],
        )
        .unwrap();
    let (closed, closed_run) = active_run(&db, "agy");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET status = 'failed', finished_at = '150', error_text = 'driver failed' WHERE id = ?1",
            [&closed_run],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', finished_at = '200' WHERE id = ?1",
            [&closed],
        )
        .unwrap();

    db.repair_terminal_run_rows().unwrap();
    for (execution, id, status) in stale {
        let run = db.list_runs(&execution).unwrap().remove(0);
        assert_eq!(run.id, id);
        assert_eq!(run.status, status);
        assert_eq!(run.started_at.as_deref(), Some("100"));
        assert_eq!(run.finished_at.as_deref(), Some("200"));
    }
    for execution in [live, undated] {
        let run = db.list_runs(&execution).unwrap().remove(0);
        assert_eq!(run.status, "active");
        assert!(run.finished_at.is_none());
    }
    let run = db.list_runs(&closed).unwrap().remove(0);
    assert_eq!(run.status, "failed");
    assert_eq!(run.finished_at.as_deref(), Some("150"));
    assert_eq!(run.error_text.as_deref(), Some("driver failed"));
    let read_report = || {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                [REPAIR_REPORT_KEY],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let original = read_report();
    let report: RepairReport = serde_json::from_str(&original).unwrap();
    assert_eq!(
        report.repaired_per_driver,
        BTreeMap::from([
            ("agy".into(), 1),
            ("claude".into(), 2),
            ("codex".into(), 1),
            ("grok".into(), 1)
        ])
    );
    assert_eq!(report.missing_end_time_per_driver, BTreeMap::from([("grok".into(), 1)]));
    db.repair_terminal_run_rows().unwrap();
    assert_eq!(read_report(), original);
}

#[test]
fn repair_kill_switch_and_rollback_leave_repair_retryable() {
    let db = WorkDb::open_in_memory().unwrap();
    let (execution, _) = active_run(&db, "codex");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed', finished_at = '200' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.set_metadata(boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG, "false")
        .unwrap();
    db.repair_terminal_run_rows().unwrap();
    assert!(db.list_runs(&execution).unwrap()[0].finished_at.is_none());
    db.set_metadata(boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG, "true")
        .unwrap();
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_repair_marker BEFORE INSERT ON metadata
        WHEN NEW.key = 'terminal_run_closure_repair_v1'
        BEGIN SELECT RAISE(ABORT, 'injected marker failure'); END;",
        )
        .unwrap();
    assert!(db.repair_terminal_run_rows().is_err());
    assert!(db.list_runs(&execution).unwrap()[0].finished_at.is_none());
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_repair_marker")
        .unwrap();
    db.repair_terminal_run_rows().unwrap();
    assert_eq!(db.list_runs(&execution).unwrap()[0].finished_at.as_deref(), Some("200"));
}
