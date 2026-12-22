//! Regression coverage for terminal ordering, retry history and bounded reads.
use super::*;

#[test]
fn started_failures_after_pre_start_retries_still_blame_driver() {
    let fx = fx();
    let a = fx.stuck_chore("Retry A");
    let b = fx.stuck_chore("Retry B");
    for item in [&a, &b, &a, &b, &a] {
        let id = fx.progression_run(item, "codex", "ready", Some("driver crashed"), now() - 12 * HOUR);
        fx.sql(&format!(
            "UPDATE work_executions SET pre_start_failure_count = 1 WHERE id = '{id}';
             UPDATE work_executions SET status = 'failed', finished_at = '{}' WHERE id = '{id}'",
            now() - 12 * HOUR
        ));
    }
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);
    for item in [&a, &b] {
        let state = fx.db.progression_ladder_state(item, "S5_merge_conflict").unwrap();
        assert!(state.runs.iter().all(|r| r.driver_streak_failed && !r.launch_failed));
        assert!(!fx.db.progression_clauses(item).unwrap().unwrap().infrastructure_failing);
    }
}

#[test]
fn older_second_item_does_not_exempt_newest_single_item_failures() {
    let fx = fx();
    let a = fx.stuck_chore("Broken A");
    let b = fx.stuck_chore("Earlier B");
    fx.progression_run(&b, "codex", "failed", Some("earlier failure"), now() - 20 * HOUR);
    for _ in 0..6 {
        fx.progression_run(&a, "codex", "failed", Some("broken item"), now() - 19 * HOUR);
    }
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    let state = fx.db.progression_ladder_state(&a, "S5_merge_conflict").unwrap();
    assert!(state.runs.iter().all(|r| !r.driver_streak_failed));
    fx.db.mint_progression_executions().unwrap();
    assert!(fx.open_question(&a).is_some());
}

#[test]
fn same_second_transitions_follow_completion_order_for_activation_and_clear() {
    let fx = fx();
    let a = fx.stuck_chore("Concurrent A");
    let b = fx.stuck_chore("Concurrent B");
    let at = now() - 20 * HOUR;
    // Created first, but finishes last: this success must clear the alert.
    let final_success = fx.post_start_run(&a, ExecutionKind::Progression, "codex", "ready", None, at);
    let mut failures = Vec::new();
    for item in [&a, &b, &a, &b, &a] {
        failures.push(fx.progression_run(item, "codex", "ready", Some("crash"), at));
    }
    // Created last, finishes first: it must not clear the subsequent failures.
    fx.progression_run(&b, "codex", "completed", None, at);
    for id in failures.iter().rev() {
        fx.sql(&format!(
            "UPDATE work_executions SET status = 'failed', finished_at = '{at}' WHERE id = '{id}'"
        ));
    }
    let alerts = fx.db.active_post_start_failure_streaks().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].latest_execution_id, failures[0]);
    assert!(
        fx.db
            .progression_ladder_state(&a, "S5_merge_conflict")
            .unwrap()
            .runs
            .iter()
            .all(|r| r.driver_streak_failed)
    );
    fx.sql(&format!(
        "UPDATE work_executions SET status = 'completed', finished_at = '{at}' WHERE id = '{final_success}'"
    ));
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    let fresh = fx.progression_run(&a, "codex", "failed", Some("new item error"), at);
    let state = fx.db.progression_ladder_state(&a, "S5_merge_conflict").unwrap();
    assert!(
        !state
            .runs
            .iter()
            .find(|r| r.execution_id == fresh)
            .unwrap()
            .driver_streak_failed
    );
}

#[test]
fn streak_reads_do_not_walk_large_terminal_history() {
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product(&db).id;
    let fx = Fx { db, product };
    let a = fx.stuck_chore("History A");
    let b = fx.stuck_chore("History B");
    fx.sql(&format!(
        "WITH RECURSIVE n(v) AS (SELECT 1 UNION ALL SELECT v+1 FROM n WHERE v < 20000)
         INSERT INTO work_executions(id, work_item_id, kind, status, driver, created_at, started_at, finished_at, repo_remote_url)
         SELECT 'history_' || v, '{a}', 'progression',
                CASE WHEN v % 2 = 0 THEN 'completed' ELSE 'failed' END,
                'codex', '1', '1', '1', 'https://github.com/test/repo' FROM n"
    ));
    let mut last = String::new();
    for item in [&a, &b, &a, &b, &a] {
        last = fx.progression_run(item, "codex", "failed", Some("crash"), now());
    }
    fx.sql("PRAGMA shrink_memory");
    let (_, measured) = crate::db_diagnostics::read_volume::measure(|| {
        assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);
        let conn = fx.db.connect().unwrap();
        let suppressed: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM progression_driver_streak_executions WHERE execution_id = ?1)",
                [last],
                |r| r.get(0),
            )
            .unwrap();
        assert!(suppressed);
    });
    eprintln!(
        "streak read budget: {} pages, {} full-scan steps",
        measured.pages, measured.full_scan_steps
    );
    assert!(measured.full_scan_steps < 100, "{measured:?}");
    assert!(measured.pages < 64, "{measured:?}");
}

#[test]
fn upgrade_replays_existing_history_once_and_preserves_recovery() {
    let (_dir, db) = crate::test_support::open_db();
    let path = db.path().to_path_buf();
    let product = create_test_product(&db).id;
    let fx = Fx { db, product };
    let a = fx.stuck_chore("Upgrade A");
    let b = fx.stuck_chore("Upgrade B");
    for item in [&a, &b, &a, &b, &a] {
        fx.progression_run(item, "codex", "failed", Some("crash"), now() - HOUR);
    }
    {
        let conn = fx.db.connect().unwrap();
        let triggers: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'post_start_%'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for trigger in triggers {
            conn.execute_batch(&format!("DROP TRIGGER {trigger}")).unwrap();
        }
        conn.execute_batch(
            "DROP TABLE post_start_members;
             DROP TABLE post_start_terminals;
             DROP TABLE post_start_pairs;
             DROP TABLE post_start_items;
             DROP TABLE post_start_islands;
             DELETE FROM schema_migrations WHERE id = '20261130_1958_post_start_streak_state';",
        )
        .unwrap();
    }
    drop(fx);
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    assert_eq!(
        db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        5
    );
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    assert_eq!(
        db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
        5
    );
    let fx = Fx {
        db,
        product: String::new(),
    };
    fx.progression_run(&a, "codex", "completed", None, now());
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    assert!(
        fx.db
            .progression_ladder_state(&a, "S5_merge_conflict")
            .unwrap()
            .runs
            .iter()
            .all(|r| r.status == "completed" || r.driver_streak_failed)
    );
}

#[test]
fn late_run_error_classification_updates_streak_membership() {
    let fx = fx();
    let a = fx.stuck_chore("Late error A");
    let b = fx.stuck_chore("Late error B");
    for item in [&a, &b, &a, &b] {
        fx.progression_run(item, "codex", "failed", Some("crash"), now());
    }
    let id = fx.progression_run(&a, "codex", "failed", None, now());
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);
    fx.db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO work_runs(id, execution_id, agent_id, status, error_text, created_at)
         VALUES ('late_error', ?1, 'agent', 'failed', ?2, '1')",
            params![id, ENOTFOUND_ERROR],
        )
        .unwrap();
    assert!(fx.db.active_post_start_failure_streaks().unwrap().is_empty());
    fx.sql("UPDATE work_runs SET error_text = 'driver crashed' WHERE id = 'late_error'");
    assert_eq!(fx.db.active_post_start_failure_streaks().unwrap().len(), 1);
}
