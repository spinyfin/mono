use super::execution_pr_heads::*;
use crate::*;

#[test]
fn launch_pins_the_start_but_stop_only_moves_the_nudge_baseline() {
    let db = crate::test_support::open_with_cached_schema(":memory:".into()).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Starting commits");
    let chore = crate::test_support::create_test_chore_manual(&db, product.id, "Repair");
    let run = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let log = crate::test_support::TraceLog::default();
    let capturing = log.install();
    db.set_execution_pr_head_before(&run.id, "failed-start").unwrap();
    db.clear_execution_pr_head_before(&run.id).unwrap();
    db.set_execution_pr_head_before(&run.id, "started-here").unwrap();
    db.pin_execution_pr_head_before(&run.id).unwrap();
    db.set_execution_pr_head_before(&run.id, "started-here").unwrap();
    assert!(db.set_execution_pr_head_before(&run.id, "outside").is_err());
    assert!(db.clear_execution_pr_head_before(&run.id).is_err());
    for head in ["outside", "later-outside"] {
        db.absorb_execution_pr_nudge_baseline(&run.id, head).unwrap();
        assert_eq!(db.execution_pr_nudge_baseline(&run.id).unwrap().as_deref(), Some(head));
        assert_eq!(
            db.get_execution(&run.id).unwrap().pr_head_before.as_deref(),
            Some("started-here")
        );
        assert!(db.execution_pr_head_baseline_absorbed(&run.id).unwrap());
    }
    drop(capturing);
    assert_eq!(
        log.count(&[&run.id, "started-here", "outside", "unattributed_head_movement"]),
        1
    );
    assert_eq!(
        log.count(&[&run.id, "outside", "later-outside", "unattributed_head_movement"]),
        1
    );
    // Even another SQL writer cannot replace or unlock the start after launch.
    let conn = db.connect().unwrap();
    assert!(
        conn.execute(
            "UPDATE work_executions SET pr_head_before = 'outside' WHERE id = ?1",
            [&run.id]
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE work_executions SET pr_head_start_pinned = 0 WHERE id = ?1",
            [&run.id]
        )
        .is_err()
    );
}

#[test]
fn upgrade_preserves_old_absorbed_evidence_and_does_not_invent_a_start() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE work_executions (
        id TEXT PRIMARY KEY, started_at TEXT, pr_head_before TEXT,
        status TEXT NOT NULL, stop_seen INTEGER NOT NULL DEFAULT 0,
        pr_head_baseline_absorbed INTEGER NOT NULL DEFAULT 0);
        INSERT INTO work_executions VALUES ('absorbed', '1', 'overwritten', 'running', 1, 1);
        INSERT INTO work_executions VALUES ('missing', '1', NULL, 'completed', 0, 0);
        INSERT INTO work_executions VALUES ('prestart', '1', 'provisional', 'ready', 0, 0);",
    )
    .unwrap();
    migrate(&conn).unwrap();
    migrate(&conn).unwrap();
    let (start, nudge, absorbed): (String, String, bool) = conn.query_row(
        "SELECT pr_head_before, pr_head_nudge_baseline, pr_head_baseline_absorbed FROM work_executions WHERE id = 'absorbed'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(start, "overwritten");
    assert_eq!(nudge, "overwritten");
    assert!(absorbed, "old overwritten records must still fail the evidence check");
    assert!(
        conn.execute(
            "UPDATE work_executions SET pr_head_before = 'invented' WHERE id = 'missing'",
            []
        )
        .is_err()
    );
    assert_eq!(
        conn.execute(
            "UPDATE work_executions SET pr_head_before = 'retried' WHERE id = 'prestart'",
            []
        )
        .unwrap(),
        1
    );
}
