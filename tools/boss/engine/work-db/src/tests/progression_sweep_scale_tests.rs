//! The progression sweep's statements on a production-shaped board: what each
//! one reads, and that the work a pass does follows the open items and the
//! candidates rather than the history behind them.
//!
//! Every statement seeks history tables (tasks, executions, runs, attention,
//! status audit, operator questions, proposals, and retained dependency edges)
//! rather than walking them, except the listings' single walk of open tasks
//! through `tasks_open_idx`.
//!
//! ```sh
//! bazel test //tools/boss/engine/work-db:work_db_scale_test --test_filter=progression_sweep_scale \
//!   --test_output=all --test_arg=--nocapture
//! ```
use super::wait_scale_fixture::{open_seeded, seeded_path};
use super::*;
use crate::db_diagnostics::read_volume::{Measured, measure};
use std::collections::HashMap;
use std::sync::LazyLock;

/// Tables whose size follows the history of the board. A sweep statement may
/// seek them but never walk them, nor any of their indexes, except the
/// listing's one walk of the open tasks through `tasks_open_idx`.
const HISTORY_TABLES: &[&str] = &[
    "tasks",
    "work_executions",
    "work_runs",
    "work_attention_items",
    "task_status_audit",
    "operator_questions",
    "operator_question_links",
    "worker_proposals",
    "work_item_dependencies",
];

/// Done history appended by [`grow_history`]: every row is finished work on
/// tasks no candidate depends on, which is what accumulates in a long-lived
/// database.
const HISTORY_SQL: &str = r#"
CREATE TEMP TABLE hist_n(n INTEGER PRIMARY KEY);
WITH RECURSIVE s(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM s WHERE n < 14999)
INSERT INTO hist_n SELECT n FROM s;
INSERT INTO tasks(id, product_id, kind, name, description, status, created_at, updated_at, autostart, short_id,
                  pr_url, pr_head_sha, completed_at, parent_task_id)
SELECT printf('task_hist%05d', n), 'prod_waitcontrol', CASE WHEN n % 3 = 2 THEN 'revision' ELSE 'chore' END,
       printf('History %d', n), 'Finished work.', 'done', '1700000000', '1700000000', 1, 100000 + n,
       CASE WHEN n % 3 <> 2 THEN printf('https://example.invalid/hist/pull/%d', n) END, 'head', '1700000400',
       CASE WHEN n % 3 = 2 THEN printf('task_hist%05d', n - 1) END
FROM hist_n;
INSERT INTO task_status_audit(work_item_id, property, old_value, new_value, changed_at, actor, basis)
SELECT printf('task_hist%05d', n), p.property, 'active', p.value, '1700000100', 'engine', 'synthetic'
FROM hist_n
JOIN (SELECT 'status' AS property, 'in_review' AS value UNION ALL SELECT 'status', 'done'
      UNION ALL SELECT 'blocked_reason', 'ci_failure' UNION ALL SELECT 'ci_required_state', 'success') p;
INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, started_at, finished_at,
                            launch_failed)
SELECT printf('exec_hist%05d_%s', n, x.suffix), printf('task_hist%05d', n), x.kind, x.status,
       'https://example.invalid/wait-control', '1700000000', '1700000010', '1700000100', 0
FROM hist_n
JOIN (SELECT 'i' AS suffix, 'chore_implementation' AS kind, 'completed' AS status
      UNION ALL SELECT 'p', 'progression', 'completed'
      UNION ALL SELECT 'r', 'pr_review', 'completed') x;
INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at, finished_at)
SELECT 'run_' || e.id, e.id, 'synthetic', 'completed', e.created_at, e.started_at, e.finished_at
FROM work_executions e WHERE e.id LIKE 'exec_hist%';
INSERT INTO work_attention_items(id, execution_id, work_item_id, kind, status, title, body_markdown, created_at,
                                 resolved_at)
SELECT printf('attn_hist%05d_%s', n, a.suffix),
       CASE WHEN a.suffix = 'e' THEN printf('exec_hist%05d_i', n) END,
       CASE WHEN a.suffix = 't' THEN printf('task_hist%05d', n) END,
       a.kind, 'resolved', 'Finished attention', 'Resolved long ago.', '1700000050', '1700000090'
FROM hist_n
JOIN (SELECT 't' AS suffix, 'ci_failure' AS kind UNION ALL SELECT 'e', 'worker_recovery_exhausted') a;
INSERT INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at)
SELECT printf('task_hist%05d', n), printf('task_hist%05d', n - 1), 'blocks', '1700000000'
FROM hist_n WHERE n > 0;
DROP TABLE hist_n;
"#;

/// Immutable analyzed copy of `wait_scale_fixture::SEEDED`, built once per
/// process. Each caller copies this closed file to a private `TempDir` and
/// attaches a fresh `WorkDb` so planner statistics are loaded cold and no state
/// is shared between tests.
static ANALYZED_SEEDED: LazyLock<(tempfile::TempDir, PathBuf)> = LazyLock::new(|| {
    let (dir, path) = disk_db_path("progression-sweep-analyzed-template");
    std::fs::copy(seeded_path(), &path).unwrap();
    crate::test_support::seed_existing_raw(&path, false, |conn| {
        conn.execute_batch("ANALYZE;").unwrap();
    });
    (dir, path)
});

/// Immutable copy of `wait_scale_fixture::SEEDED` with [`HISTORY_SQL`] (~210k
/// finished history rows) and `ANALYZE` applied once per process. Callers open
/// private file copies via [`open_grown_analyzed`].
static GROWN_ANALYZED_SEEDED: LazyLock<(tempfile::TempDir, PathBuf)> = LazyLock::new(|| {
    let (dir, path) = disk_db_path("progression-sweep-grown-template");
    std::fs::copy(seeded_path(), &path).unwrap();
    crate::test_support::seed_existing_raw(&path, false, |conn| {
        conn.execute_batch(&format!("BEGIN; {HISTORY_SQL} COMMIT; ANALYZE;"))
            .unwrap();
    });
    (dir, path)
});

/// Fresh attachment to a private copy of [`ANALYZED_SEEDED`]: statistics are
/// read from disk and the connection's page cache starts cold.
fn open_analyzed(label: &str) -> (tempfile::TempDir, WorkDb) {
    let (dir, path) = disk_db_path(label);
    std::fs::copy(&ANALYZED_SEEDED.1, &path).unwrap();
    (dir, WorkDb::open_existing(path).unwrap())
}

/// Fresh attachment to a private copy of [`GROWN_ANALYZED_SEEDED`]: statistics
/// are read from disk and the connection's page cache starts cold.
fn open_grown_analyzed(label: &str) -> (tempfile::TempDir, WorkDb) {
    let (dir, path) = disk_db_path(label);
    std::fs::copy(&GROWN_ANALYZED_SEEDED.1, &path).unwrap();
    (dir, WorkDb::open_existing(path).unwrap())
}

/// The cursors `sql` opens on a history table or one of its indexes that it
/// then rewinds, that is walks from one end instead of seeking. `allowed`
/// names indexes the statement may walk.
fn history_walks(conn: &Connection, sql: &str, allowed: &[&str]) -> Vec<String> {
    let placeholders = HISTORY_TABLES.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let roots: HashMap<i64, String> = conn
        .prepare(&format!(
            "SELECT rootpage, name FROM sqlite_schema WHERE tbl_name IN ({placeholders}) AND rootpage > 0"
        ))
        .unwrap()
        .query_map(rusqlite::params_from_iter(HISTORY_TABLES), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut stmt = conn.prepare(&format!("EXPLAIN {sql}")).unwrap();
    let params = vec![rusqlite::types::Value::Text("[]".into()); stmt.parameter_count()];
    let ops = stmt
        .query_map(rusqlite::params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let opened: HashMap<i64, &String> = ops
        .iter()
        .filter(|(op, _, _, db)| op == "OpenRead" && *db == 0)
        .filter_map(|(_, cursor, root, _)| roots.get(root).map(|name| (*cursor, name)))
        .collect();
    let mut walks: Vec<String> = ops
        .iter()
        .filter(|(op, ..)| matches!(op.as_str(), "Rewind" | "Last"))
        .filter_map(|(_, cursor, ..)| opened.get(cursor))
        .filter(|name| !allowed.contains(&name.as_str()))
        .map(|name| (*name).clone())
        .collect();
    walks.sort();
    walks.dedup();
    walks
}

fn plan_of(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let params = vec![rusqlite::types::Value::Text("[]".into()); stmt.parameter_count()];
    stmt.query_map(rusqlite::params_from_iter(params), |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The sweep's statements, with the indexes each may walk.
fn sweep_statements() -> Vec<(&'static str, String, Vec<&'static str>)> {
    vec![
        (
            "candidate listing",
            "SELECT work_item_id FROM progression_candidates ORDER BY stuck_since, work_item_id".into(),
            vec!["tasks_open_idx"],
        ),
        (
            "network candidate listing",
            crate::progression_network::network_candidates_sql(),
            vec!["tasks_open_idx"],
        ),
        (
            "launch backoff",
            crate::progression_candidates::launch_backoff_sql(),
            vec!["tasks_open_idx"],
        ),
        (
            "infrastructure-failure probe",
            "SELECT EXISTS(SELECT 1 FROM progression_run_state WHERE infrastructure_failing)".into(),
            vec!["tasks_open_idx"],
        ),
        (
            "launch-backoff probe",
            "SELECT EXISTS(SELECT 1 FROM progression_run_state WHERE launch_backoff_until IS NOT NULL)".into(),
            vec!["tasks_open_idx"],
        ),
        (
            "write-phase candidate re-check",
            crate::progression_candidates::recheck_candidates_sql(),
            vec![],
        ),
        (
            "write-phase infrastructure-failure re-check",
            crate::progression_ladder::infrastructure_failed_items_sql(true),
            vec![],
        ),
        (
            "retractable questions",
            crate::progression_ladder::RETRACTABLE_QUESTIONS_SQL.into(),
            vec![],
        ),
        (
            "single-item clauses",
            "SELECT * FROM progression_candidate_clauses WHERE work_item_id = ?1".into(),
            vec![],
        ),
    ]
}

fn assert_no_history_walks(label: &str, db: &WorkDb) {
    let conn = db.connect().unwrap();
    for (name, sql, allowed) in sweep_statements() {
        let walks = history_walks(&conn, &sql, &allowed);
        assert!(
            walks.is_empty(),
            "{name} ({label}) walks {walks:?} instead of seeking it:\n  {}",
            plan_of(&conn, &sql).join("\n  ")
        );
    }
    // A skip-scan seeks rather than rewinds, so the walk check above does not
    // see it, but it still visits every entry of the index it skips through.
    for (name, sql, _) in sweep_statements() {
        let plan = plan_of(&conn, &sql);
        assert!(
            plan.iter().all(|step| !step.contains("ANY(")),
            "{name} ({label}) skip-scans an index: {plan:#?}"
        );
    }
    // The re-checks are sought by id: the open-task walk the listing makes
    // is exactly what they must not repeat.
    for (name, sql, _) in sweep_statements()
        .into_iter()
        .filter(|(_, _, allowed)| allowed.is_empty())
    {
        let plan = plan_of(&conn, &sql);
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN t ")),
            "{name} ({label}) walks the open tasks: {plan:#?}"
        );
    }
}

/// `EXPLAIN` the sweep's statements: none walks a history table or one of its
/// indexes, with or without planner statistics, before or after the history
/// grows. The listings walk the open tasks (every open task is evaluated) and
/// nothing else.
#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn progression_sweep_statements_seek_history_instead_of_walking_it() {
    let (_plain_dir, plain_db) = open_seeded("progression-sweep-plans-plain");
    let (_stats_dir, stats_db) = open_analyzed("progression-sweep-plans-stats");
    let (_grown_dir, grown_db) = open_grown_analyzed("progression-sweep-plans-grown");
    assert_no_history_walks("no statistics", &plain_db);
    assert_no_history_walks("statistics", &stats_db);
    assert_no_history_walks("grown history, statistics", &grown_db);
}

/// The guard above must catch a walk hidden inside a correlated attention
/// lookup, matching the shape of the sweep statements. Unary `+` prevents index
/// use on the attention predicates so the subquery must walk the table.
#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn history_walk_guard_rejects_or_attention_lookup() {
    let (_dir, db) = open_seeded("progression-sweep-guard");
    let conn = db.connect().unwrap();
    let walks = history_walks(
        &conn,
        "SELECT t.id FROM tasks t WHERE t.id = 'task_ws03600' AND EXISTS (
             SELECT 1 FROM work_attention_items wa WHERE +wa.status = 'open'
               AND (+wa.work_item_id = t.id
                    OR +wa.execution_id IN (SELECT wx.id FROM work_executions wx WHERE wx.work_item_id = t.id)))",
        &[],
    );
    assert!(!walks.is_empty(), "an OR attention lookup should walk attention rows");
}

struct Pass {
    candidates: usize,
    read: Measured,
    write: Measured,
}

/// One sweep pass with nothing cleared away, measured in its two halves.
fn measure_pass(db: &WorkDb) -> Pass {
    let (read, read_cost) = measure(|| db.read_progression_pass(None).unwrap());
    let (_, write_cost) = measure(|| db.mint_read_progression_pass(&read).unwrap());
    Pass {
        candidates: read.candidates.len(),
        read: read_cost,
        write: write_cost,
    }
}

fn report(label: &str, pass: &Pass) {
    println!(
        "progression_sweep_scale {label}: candidates={} read pages={} full_scan_steps={} statements={} \
         held={:?} | write pages={} full_scan_steps={} statements={} held={:?}",
        pass.candidates,
        pass.read.pages,
        pass.read.full_scan_steps,
        pass.read.statements,
        pass.read.held,
        pass.write.pages,
        pass.write.full_scan_steps,
        pass.write.statements,
        pass.write.held,
    );
}

/// A pass's cost follows the open items and the candidates, not the history.
///
/// Two copies of the board are measured, one with fifteen thousand finished
/// tasks added (with their ledger rows, executions, runs and attention); the
/// pass reads the same number of rows by full scan on both. The write half, the only part under
/// the writer lock, re-checks the candidates by id: its full-scan work is a
/// small constant per candidate and never reaches the open-task walk the
/// read half makes.
#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn progression_sweep_pass_work_is_bounded_by_open_items_and_candidates() {
    let (_seeded_dir, seeded_db) = open_analyzed("progression-sweep-scale-seeded");
    let (_grown_dir, db) = open_grown_analyzed("progression-sweep-scale-grown");
    let (_single_dir, single) = open_grown_analyzed("progression-sweep-scale-single");
    let before = measure_pass(&seeded_db);
    report("seeded", &before);
    assert!(before.candidates > 0, "the fixture must have candidates");

    let after = measure_pass(&db);
    report("grown history", &after);
    assert_eq!(after.candidates, before.candidates);
    assert_eq!(
        after.read.full_scan_steps,
        before.read.full_scan_steps,
        "the read half must not walk history: {before:?} vs {after:?}",
        before = before.read,
        after = after.read
    );
    assert_eq!(
        after.write.full_scan_steps, before.write.full_scan_steps,
        "the write half must not walk history"
    );
    let candidates = u64::try_from(after.candidates).unwrap();
    // The write half's full-scan steps are over each candidate's own rows
    // (its ledger episode, materialized one candidate at a time) and a few
    // small sets, so they grow with the candidates re-checked: the batch
    // costs no more than twice one candidate's re-check per candidate.
    let single_listing = single.read_progression_pass(None).unwrap();
    // Demonstrate state isolation across copies of `GROWN_ANALYZED_SEEDED`:
    // `measure_pass(&db)` minted every candidate on `db`, while `single` must
    // still observe the untouched candidate set.
    assert_eq!(
        single_listing.candidates.len(),
        after.candidates,
        "private copy of grown-history template must not observe writes from sibling copy"
    );
    let first = crate::progression_candidates::ProgressionPassRead {
        candidates: single_listing.candidates.into_iter().take(1).collect(),
        infrastructure_failed: Vec::new(),
    };
    let (mint, one) = measure(|| single.mint_read_progression_pass(&first).unwrap());
    assert_eq!(mint.minted.len(), 1);
    println!(
        "progression_sweep_scale one candidate: write pages={} full_scan_steps={}",
        one.pages, one.full_scan_steps
    );
    assert!(one.full_scan_steps > 0);
    assert!(
        one.full_scan_steps * 10 < after.read.full_scan_steps,
        "re-checking one candidate ({} steps) must cost a small fraction of the listing ({} steps)",
        one.full_scan_steps,
        after.read.full_scan_steps
    );
    assert!(
        after.write.full_scan_steps <= one.full_scan_steps * candidates * 2,
        "the write half's full-scan work must follow the candidates: {} steps for {candidates}, {} for one",
        after.write.full_scan_steps,
        one.full_scan_steps
    );
}
