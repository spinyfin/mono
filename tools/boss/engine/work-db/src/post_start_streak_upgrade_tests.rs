//! The one-time post-start streak upgrade runs inside `WorkDb::init`, before
//! the engine binds its sockets and before the planner has any statistics for
//! the `post_start_*` tables.
use super::*;

/// Named upgrade steps, in the order they are applied.
const INTENTIONAL_OUTCOMES: &str = "20261215_1200_post_start_streak_intentional_outcomes";
const RESET_BOUNDARIES: &str = "20261216_0332_post_start_streak_reset_boundaries";

/// Open a file database, seed it, forget the named upgrade steps, and reopen
/// it. `audit` counts the terminals the upgrade inserts.
fn upgrade(forgotten: &[&str], seed: impl FnOnce(&Fx)) -> (tempfile::TempDir, WorkDb) {
    let (dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let product = create_test_product(&db).id;
    let fx = Fx { db, product };
    seed(&fx);
    for id in forgotten {
        fx.sql(&format!("DELETE FROM schema_migrations WHERE id = '{id}'"));
    }
    fx.sql(
        "DELETE FROM metadata WHERE key = 'post_start_reset_boundaries';
         CREATE TABLE replay_audit(sequence INTEGER);
         CREATE TRIGGER replay_audit AFTER INSERT ON post_start_terminals BEGIN
             INSERT INTO replay_audit VALUES (NEW.sequence);
         END;",
    );
    drop(fx);
    (dir, crate::test_support::open_with_cached_schema(path).unwrap())
}

fn count(db: &WorkDb, sql: &str) -> i64 {
    db.connect().unwrap().query_row(sql, [], |row| row.get(0)).unwrap()
}

fn seed_runs(fx: &Fx, runs: usize) {
    let items = [fx.stuck_chore("First"), fx.stuck_chore("Second")];
    for n in 0..runs {
        fx.post_start_run(
            &items[n % 2],
            ExecutionKind::TaskImplementation,
            ["bedrock", "codex"][n / 2 % 2],
            if n % 8 < 5 { "failed" } else { "completed" },
            None,
            now(),
        );
    }
}

#[test]
fn reset_boundary_recovery_seeks_terminals_by_sequence_without_statistics() {
    let fx = fx();
    let conn = fx.db.connect().unwrap();
    // A long-lived database has statistics for `work_executions` (here 54,192
    // rows over seven statuses) but none for the streak tables, which were
    // created after its last `ANALYZE`. The planner reads only these numbers,
    // so they stand in for the history itself.
    conn.execute_batch(
        "DELETE FROM sqlite_stat1;
         INSERT INTO sqlite_stat1 VALUES
             ('work_executions', 'work_executions_ready_idx', '54192 7742 7742 1'),
             ('work_executions', 'sqlite_autoindex_work_executions_1', '54192 1');
         ANALYZE sqlite_schema;",
    )
    .unwrap();
    let plan = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            super::super::schema::reset_boundaries_sql()
        ))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let step = |prefix: &str| {
        plan.iter()
            .position(|line| line.starts_with(prefix))
            .unwrap_or_else(|| panic!("no `{prefix}` step in {plan:#?}"))
    };
    let terminals = step("SEARCH t ");
    let executions = step("SEARCH x ");
    assert_eq!(
        plan[terminals], "SEARCH t USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)",
        "{plan:#?}"
    );
    assert_eq!(
        plan[executions], "SEARCH x USING INDEX sqlite_autoindex_work_executions_1 (id=?)",
        "{plan:#?}"
    );
    assert!(terminals < executions, "terminals must drive the join: {plan:#?}");
}

#[test]
fn upgrade_replays_terminal_history_once() {
    let (_dir, db) = upgrade(&[INTENTIONAL_OUTCOMES, RESET_BOUNDARIES], |fx| seed_runs(fx, 20));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM replay_audit"), 20);
}

#[test]
fn reset_boundary_step_alone_classifies_main_ci_holds_without_replaying() {
    let (_dir, db) = upgrade(&[RESET_BOUNDARIES], |fx| {
        seed_runs(fx, 4);
        fx.sql(
            "INSERT INTO ci_main_red_waits(id, work_item_id, parent_work_item_id, repo_slug, check_name,
                     claimed_main_sha, failing_main_sha, created_at, updated_at)
             SELECT 'wait', work_item_id, work_item_id, 'o/r', 'ci', 'a', 'a', finished_at, finished_at
             FROM work_executions ORDER BY rowid LIMIT 1;
             INSERT INTO worker_proposals(id, execution_id, kind, payload_json, idempotency_key, state, created_at)
             SELECT 'proposal', id, 'run_done', '{\"main_red\":{}}', 'key', 'applied', finished_at
             FROM work_executions ORDER BY rowid LIMIT 1;",
        );
    });
    assert_eq!(count(&db, "SELECT COUNT(*) FROM replay_audit"), 0);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM work_executions WHERE terminal_cause = 'waiting_main_ci'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM post_start_members m
             JOIN work_executions x ON x.id = m.execution_id WHERE x.terminal_cause IS NOT NULL"
        ),
        0
    );
}
