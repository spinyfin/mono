use super::*;

fn legacy_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE tasks (id TEXT PRIMARY KEY, kind TEXT, status TEXT, completed_at TEXT);
         CREATE TABLE operator_questions (id TEXT PRIMARY KEY, status TEXT, answered_at TEXT);
         CREATE TABLE work_executions (id TEXT PRIMARY KEY, work_item_id TEXT, owner_task_id TEXT,
            kind TEXT, status TEXT, run_done_outcome TEXT, run_done_declared_at TEXT, finished_at TEXT, created_at TEXT,
            pr_head_after TEXT, revision_stop_contributed_head TEXT);
         CREATE TABLE task_status_audit (id INTEGER PRIMARY KEY, work_item_id TEXT, property TEXT,
            old_value TEXT, new_value TEXT, basis TEXT, changed_at TEXT, age_is_lower_bound INTEGER);",
    )
    .unwrap();
    conn
}

fn delivered(conn: &Connection, id: &str) -> Option<String> {
    conn.query_row("SELECT revision_delivered_at FROM tasks WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn migration_recovers_only_durable_delivery_times_and_is_idempotent() {
    let conn = legacy_db();
    conn.execute_batch(
        "INSERT INTO tasks VALUES ('declared', 'revision', 'in_review', NULL),
            ('audited', 'revision', 'done', '1790000900'),
            ('completed', 'revision', 'done', '1790000300'),
            ('unknown', 'revision', 'in_review', NULL),
            ('archived', 'revision', 'archived', '1790000400');
         INSERT INTO work_executions VALUES ('execution', 'declared', NULL, 'revision_implementation', 'completed',
            'delivered', '1790000100', '1790000200', '1790000000', NULL, NULL);
         INSERT INTO task_status_audit VALUES (1, 'audited', 'status', 'active', 'in_review',
            'record_worker_pr_completion', '1790000200', 0),
            (2, 'unknown', 'status', 'active', 'in_review', 'unknown_legacy', '1790000500', 1);
         INSERT INTO operator_questions VALUES ('unknown_withdrawal', 'withdrawn', '1790000400');",
    )
    .unwrap();
    migrate(&conn).unwrap();
    migrate(&conn).unwrap();
    assert_eq!(delivered(&conn, "declared").as_deref(), Some("1790000100"));
    assert_eq!(delivered(&conn, "audited").as_deref(), Some("1790000200"));
    assert_eq!(delivered(&conn, "completed").as_deref(), Some("1790000300"));
    assert_eq!(delivered(&conn, "unknown"), None);
    assert_eq!(delivered(&conn, "archived"), None);
    let withdrawn: Option<String> = conn
        .query_row(
            "SELECT withdrawn_at FROM operator_questions WHERE id = 'unknown_withdrawal'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(withdrawn, None);
}

#[test]
fn live_delivery_and_bulk_withdrawals_stamp_the_transition_once() {
    let mut conn = legacy_db();
    migrate(&conn).unwrap();
    conn.execute_batch(
        "INSERT INTO tasks (id, kind, status) VALUES ('revision', 'revision', 'active');
         INSERT INTO work_executions (id, work_item_id, kind) VALUES ('execution', 'revision', 'revision_implementation');
         UPDATE work_executions SET run_done_outcome = 'delivered', run_done_declared_at = '1790000100'
            WHERE id = 'execution';
         INSERT INTO operator_questions (id, status) VALUES ('a', 'open'), ('b', 'open');",
    ).unwrap();
    assert_eq!(delivered(&conn, "revision"), None, "declaration is not delivery");
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = 'revision'", [])
        .unwrap();
    let occurrence = delivered(&conn, "revision").unwrap();
    assert_ne!(occurrence, "1790000100");
    conn.execute(
        "UPDATE tasks SET status = 'done', completed_at = '1790000900' WHERE id = 'revision'",
        [],
    )
    .unwrap();
    assert_eq!(delivered(&conn, "revision"), Some(occurrence));
    // A rollback must also roll back the occurrence timestamp.
    {
        let tx = conn.transaction().unwrap();
        tx.execute("UPDATE operator_questions SET status = 'withdrawn'", [])
            .unwrap();
        let missing: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE withdrawn_at IS NULL)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!missing);
        tx.rollback().unwrap();
    }
    let recorded: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE withdrawn_at IS NOT NULL)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!recorded);
    conn.execute("UPDATE operator_questions SET status = 'withdrawn'", [])
        .unwrap();
    conn.execute("UPDATE operator_questions SET withdrawn_at = '1790000100'", [])
        .unwrap();
    conn.execute("UPDATE operator_questions SET status = 'withdrawn'", [])
        .unwrap();
    let changed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE withdrawn_at != '1790000100')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!changed, "repeated observations must not move the occurrence time");
}

#[test]
fn full_schema_snapshot_projects_delivery_and_withdrawal_times() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::test_support::open_with_cached_schema(dir.path().join("history.db")).unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "INSERT INTO products (id, name, slug, status, created_at, updated_at)
            VALUES ('product', 'Timeline', 'timeline', 'active', '1790000000', '1790000000');
         INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
            VALUES ('root', 'product', 'task', 'Root', 'active', '1790000000', '1790000000');
         INSERT INTO tasks (id, product_id, kind, parent_task_id, name, status, created_at, updated_at)
            VALUES ('revision', 'product', 'revision', 'root', 'Revision', 'active', '1790000000', '1790000000');
         UPDATE tasks SET status = 'in_review' WHERE id = 'revision';
         INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
            VALUES ('question', 'root', 'execution', 'proposal', '{}', 'open', '1790000000');
         UPDATE operator_questions SET status = 'withdrawn' WHERE id = 'question';",
    )
    .unwrap();
    drop(conn);
    let snapshot = db.work_item_history_snapshot("root").unwrap();
    assert!(snapshot.revisions[0].revision_delivered_at.is_some());
    assert!(snapshot.revisions[0].completed_at.is_none());
    assert!(snapshot.operator_questions[0].withdrawn_at.is_some());
}

#[test]
fn new_runs_record_start_and_terminal_times_without_overwriting_explicit_times() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::test_support::open_with_cached_schema(dir.path().join("runs.db")).unwrap();
    db.connect()
        .unwrap()
        .execute_batch(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
         VALUES ('execution', 'root', 'task_implementation', 'running', 'repo', '1790000000');",
        )
        .unwrap();
    for status in ["starting", "active", "completed", "failed", "cancelled", "orphaned"] {
        let run = db
            .create_run(
                boss_protocol::CreateRunInput::builder()
                    .execution_id("execution")
                    .agent_id("worker")
                    .status(status)
                    .build(),
            )
            .unwrap();
        assert_eq!(run.started_at.as_deref(), Some(run.created_at.as_str()));
        if !matches!(status, "starting" | "active") {
            assert_eq!(run.finished_at.as_deref(), Some(run.created_at.as_str()));
        } else {
            assert_eq!(run.finished_at, None);
        }
    }
    let run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id("execution")
                .agent_id("worker")
                .status("completed")
                .started_at("1790000100")
                .finished_at("1790000200")
                .build(),
        )
        .unwrap();
    assert_eq!(run.started_at.as_deref(), Some("1790000100"));
    assert_eq!(run.finished_at.as_deref(), Some("1790000200"));
}

#[test]
fn head_observation_is_recorded_before_execution_finishes_and_not_refreshed() {
    let conn = legacy_db();
    migrate(&conn).unwrap();
    conn.execute_batch(
        "INSERT INTO work_executions (id) VALUES ('execution');
        UPDATE work_executions SET pr_head_after = 'head' WHERE id = 'execution';",
    )
    .unwrap();
    let (head_time, finished): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT pr_head_recorded_at, finished_at FROM work_executions WHERE id = 'execution'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(head_time.is_some());
    assert!(finished.is_none());
    conn.execute_batch(
        "UPDATE work_executions SET pr_head_recorded_at = '1790000100';
        UPDATE work_executions SET revision_stop_contributed_head = 'head';",
    )
    .unwrap();
    let recorded: String = conn
        .query_row("SELECT pr_head_recorded_at FROM work_executions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(recorded, "1790000100");
}

#[test]
fn unsuccessful_declarations_never_record_delivery_live_or_during_migration() {
    for status in ["running", "failed", "orphaned"] {
        for live in [false, true] {
            let conn = legacy_db();
            if live {
                migrate(&conn).unwrap();
            }
            conn.execute(
                "INSERT INTO tasks (id, kind, status) VALUES ('revision', 'revision', 'active')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status)
                 VALUES ('execution', 'revision', 'revision_implementation', ?1)",
                [status],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_executions SET run_done_outcome = 'delivered',
                 run_done_declared_at = '1790000100', finished_at = '1790000200'",
                [],
            )
            .unwrap();
            if !live {
                migrate(&conn).unwrap();
            }
            assert_eq!(delivered(&conn, "revision"), None, "{status}, live={live}");
        }
    }
}

#[test]
fn parent_merge_preserves_migrated_unknown_delivery_time() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::test_support::open_with_cached_schema(dir.path().join("legacy-review.db")).unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "DROP TRIGGER history_revision_insert_delivered;
         INSERT INTO products (id, name, slug, status, created_at, updated_at)
            VALUES ('product', 'Timeline', 'timeline', 'active', '1790000000', '1790000000');
         INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
            VALUES ('root', 'product', 'task', 'Root', 'active', '1790000000', '1790000000');
         INSERT INTO tasks (id, product_id, kind, parent_task_id, name, status, created_at, updated_at)
            VALUES ('legacy', 'product', 'revision', 'root', 'Legacy', 'in_review', '1790000000', '1790000000'),
                   ('new', 'product', 'revision', 'root', 'New', 'active', '1790000000', '1790000000');",
    )
    .unwrap();
    migrate(&conn).unwrap();
    assert_eq!(delivered(&conn, "legacy"), None);
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = 'new'", [])
        .unwrap();
    let new_delivery = delivered(&conn, "new").unwrap();
    crate::chain_helpers::flip_in_review_revisions_to_done(&conn, "root", "1890000000").unwrap();
    assert_eq!(delivered(&conn, "legacy"), None);
    assert_eq!(delivered(&conn, "new"), Some(new_delivery));
    // Even a repeated backfill must not reinterpret the parent merge as delivery.
    migrate(&conn).unwrap();
    assert_eq!(delivered(&conn, "legacy"), None);
    drop(conn);
    let snapshot = db.work_item_history_snapshot("root").unwrap();
    let legacy = snapshot.revisions.iter().find(|r| r.id == "legacy").unwrap();
    assert_eq!(legacy.status, "done");
    assert_eq!(legacy.completed_at.as_deref(), Some("1890000000"));
    assert_eq!(legacy.revision_delivered_at, None);
}
