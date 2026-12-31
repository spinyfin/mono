use boss_protocol::OpenRouterWeeklyBudgetStatus;
use chrono::FixedOffset;
use rusqlite::{Connection, params};

use super::*;
use crate::db_diagnostics::read_volume::measure;
use crate::openrouter_budget::{WeekZone, evaluate, provider_rows_sql};
use crate::test_support::open_db;

/// Wednesday 2026-12-30 12:00 UTC; its week starts Monday 2026-12-28.
const NOW: i64 = 1_798_632_000;
const WEEK_START: i64 = 1_798_416_000;

fn status(conn: &Connection) -> OpenRouterWeeklyBudgetStatus {
    evaluate(conn, NOW, WeekZone::Fixed(FixedOffset::east_opt(0).unwrap()))
}

fn set_week_scoped(conn: &Connection, enabled: bool) {
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![
            boss_feature_flags::OPENROUTER_WEEK_SCOPED_SPEND_READ_FLAG,
            enabled.to_string()
        ],
    )
    .unwrap();
}

/// The status from the indexed read, checked against the read of every run.
fn agreed_status(conn: &Connection) -> OpenRouterWeeklyBudgetStatus {
    set_week_scoped(conn, false);
    let all_runs = status(conn);
    set_week_scoped(conn, true);
    let week_scoped = status(conn);
    assert_eq!(week_scoped, all_runs);
    week_scoped
}

fn insert_exec(conn: &Connection, id: &str, driver: Option<&str>) {
    conn.execute(
        "INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, driver)
         VALUES (?1, 'item', 'chore_implementation', 'completed', 'repo', '100', ?2)",
        params![id, driver],
    )
    .unwrap();
}

fn insert_run(conn: &Connection, id: &str, exec: &str, started: Option<&str>, finished: Option<&str>) {
    conn.execute(
        "INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at, finished_at,
                               input_tokens, output_tokens)
         VALUES (?1, ?2, 'agent', 'completed', '100', ?3, ?4, 1000000, 1000000)",
        params![id, exec, started, finished],
    )
    .unwrap();
}

fn insert_requests(conn: &Connection, run: &str) {
    conn.execute(
        "INSERT INTO run_provider_requests(run_id, gateway, serving_provider, requests, throttled, failed, uncosted,
             prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens, reported_cost_nanos)
         VALUES (?1, 'openrouter', 'p', 1, 0, 0, 0, 10, 0, 0, 10, 1000000000)",
        [run],
    )
    .unwrap();
}

fn flagged(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT id FROM work_runs WHERE openrouter_run = 1 ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn the_weekly_read_searches_the_index_instead_of_scanning_runs() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    for sql in [WEEK_RUNS_SQL.to_owned(), provider_rows_sql(true)] {
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params!["openrouter", WEEK_START], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.starts_with(&format!("SEARCH wr USING INDEX {INDEX_NAME} (<expr>>?"))),
            "{plan:#?}"
        );
        assert!(plan.iter().all(|step| !step.starts_with("SCAN")), "{plan:#?}");
    }
}

#[test]
fn pages_read_do_not_grow_with_runs_outside_the_week_or_the_driver() {
    let (_dir, db) = open_db();
    {
        let conn = db.connect().unwrap();
        insert_exec(&conn, "open", Some("openrouter"));
        insert_exec(&conn, "other", Some("claude"));
        insert_run(&conn, "current", "open", None, Some(&(WEEK_START + 10).to_string()));
    }
    // A fresh connection per reading, so no page is already cached.
    let pages = || {
        measure(|| {
            let conn = db.connect_new().unwrap();
            status(&conn)
        })
        .1
        .pages
    };
    let before = pages();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(&format!(
            "BEGIN;
             WITH RECURSIVE s(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM s WHERE n < 3999)
             INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, finished_at, result_summary)
             SELECT printf('old_%05d', n), CASE WHEN n % 2 = 0 THEN 'open' ELSE 'other' END, 'agent', 'completed',
                    '100', CASE WHEN n % 2 = 0 THEN '{}' ELSE '{}' END, printf('%.2000c', 'x')
               FROM s;
             INSERT INTO run_provider_requests(run_id, gateway, serving_provider, requests, throttled, failed, uncosted,
                 prompt_tokens, cached_tokens, cache_write_tokens, completion_tokens, reported_cost_nanos)
             SELECT id, 'openrouter', 'p', 1, 0, 0, 0, 10, 0, 0, 10, 1
               FROM work_runs WHERE execution_id = 'open' AND id LIKE 'old_%';
             COMMIT;",
            WEEK_START - 10,
            WEEK_START + 10,
        ))
        .unwrap();
    }
    let after = pages();
    assert!(after <= before + 8, "pages grew from {before} to {after}");
}

#[test]
fn totals_match_the_read_of_every_run_across_week_boundaries() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    insert_exec(&conn, "open", Some("openrouter"));
    let before = (WEEK_START - 1).to_string();
    let at = WEEK_START.to_string();
    let after = (WEEK_START + 1).to_string();
    let next_week = (WEEK_START + 8 * 86_400).to_string();
    for (id, started, finished) in [
        ("ended_before", Some("100"), Some(before.as_str())),
        ("ended_at_start", Some("100"), Some(at.as_str())),
        ("crossed", Some(before.as_str()), Some(after.as_str())),
        ("unfinished", Some(before.as_str()), None),
        ("blank_finish", None, Some("")),
        ("next_week", Some(next_week.as_str()), None),
        ("iso_current", None, Some("2026-12-29T00:00:00Z")),
        ("iso_old", None, Some("2026-12-01 00:00:00")),
        ("padded", None, Some(" 1798416001 ")),
    ] {
        insert_run(&conn, id, "open", started, finished);
    }
    let measured = agreed_status(&conn);
    // ended_at_start, crossed, unfinished, blank_finish, iso_current, padded.
    assert_eq!(measured.spent_microusd, Some(6 * 475_000), "{measured:?}");
}

#[test]
fn an_unreadable_timestamp_still_fails_closed_on_an_old_run() {
    for (started, finished) in [(Some("garbage"), Some("100")), (None, Some("garbage"))] {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        insert_exec(&conn, "open", Some("openrouter"));
        insert_run(&conn, "bad", "open", started, finished);
        let held = agreed_status(&conn);
        assert!(held.held, "{held:?}");
    }
}

#[test]
fn each_way_of_counting_a_run_is_tracked_as_it_changes() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let finished = (WEEK_START + 10).to_string();

    insert_exec(&conn, "pinned", None);
    insert_run(&conn, "by_driver", "pinned", None, Some(&finished));
    insert_exec(&conn, "routed", None);
    insert_run(&conn, "by_decision", "routed", None, Some(&finished));
    insert_exec(&conn, "other", Some("claude"));
    insert_run(&conn, "by_requests", "other", None, Some(&finished));
    assert!(flagged(&conn).is_empty());

    conn.execute(
        "UPDATE work_executions SET driver = 'openrouter' WHERE id = 'pinned'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO execution_driver_decisions(execution_id, work_item_id, driver, reason, created_at)
         VALUES ('routed', 'item', 'openrouter', 'split', '100')",
        [],
    )
    .unwrap();
    insert_requests(&conn, "by_requests");
    assert_eq!(flagged(&conn), ["by_decision", "by_driver", "by_requests"]);
    agreed_status(&conn);

    // An explicit driver overrides the routing decision.
    conn.execute("UPDATE work_executions SET driver = 'claude' WHERE id = 'routed'", [])
        .unwrap();
    assert_eq!(flagged(&conn), ["by_driver", "by_requests"]);
    conn.execute("UPDATE work_executions SET driver = NULL WHERE id = 'routed'", [])
        .unwrap();
    assert_eq!(flagged(&conn), ["by_decision", "by_driver", "by_requests"]);

    conn.execute("DELETE FROM execution_driver_decisions", []).unwrap();
    conn.execute("DELETE FROM run_provider_requests", []).unwrap();
    assert_eq!(flagged(&conn), ["by_driver"]);
    agreed_status(&conn);
}

#[test]
fn migration_flags_the_history_and_is_repeatable() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let finished = (WEEK_START + 10).to_string();
    insert_exec(&conn, "pinned", Some("openrouter"));
    insert_run(&conn, "by_driver", "pinned", None, Some(&finished));
    insert_exec(&conn, "routed", None);
    conn.execute(
        "INSERT INTO execution_driver_decisions(execution_id, work_item_id, driver, reason, created_at)
         VALUES ('routed', 'item', 'openrouter', 'split', '100')",
        [],
    )
    .unwrap();
    insert_run(&conn, "by_decision", "routed", None, Some(&finished));
    insert_exec(&conn, "other", Some("claude"));
    insert_run(&conn, "by_requests", "other", None, Some(&finished));
    insert_requests(&conn, "by_requests");
    insert_run(&conn, "unrelated", "other", None, Some(&finished));
    conn.execute("UPDATE work_runs SET openrouter_run = 0", []).unwrap();

    migrate(&conn).unwrap();
    migrate(&conn).unwrap();
    assert_eq!(flagged(&conn), ["by_decision", "by_driver", "by_requests"]);
}
