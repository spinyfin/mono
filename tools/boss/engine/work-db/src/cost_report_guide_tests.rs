//! Runs of executions that do not bind to a task: review guides (a source
//! comparison), answer agents (a comment) and automation triage (an
//! automation). Every such run is fetched; a review guide's is also
//! attributed to the task that owns the PR it explains.

use super::*;
use crate::test_support::{
    create_active_chore, create_product, create_ready_chore_execution, open_db, seed_review_guide_series,
};
use boss_engine_storage_values::RunCostSnapshot;

const REPO: &str = "https://github.com/acme/widget.git";

/// A task with one review guide series, as `(task id, comparison id)`.
fn task_with_guide_series(db: &WorkDb, name: &str) -> (String, String) {
    let product = create_product(db);
    let task = create_active_chore(db, &product, name);
    let (_series, comparison) = seed_review_guide_series(db, &task);
    (task, comparison)
}

/// Dispatches a review guide for `comparison` the way the engine does: the
/// execution binds to the comparison, a run starts, and the run's usage (if
/// any) is written by the same snapshot writer the transcript capture uses.
/// Returns `(execution id, run id)`.
fn completed_guide_run(db: &WorkDb, comparison: &str, usage: Option<RunCostSnapshot>) -> (String, String) {
    let execution = db.create_pr_review_guide_execution(comparison, REPO).unwrap();
    assert_eq!(execution.work_item_id, comparison, "a guide binds to its comparison");
    let (_, run) = db
        .start_execution_run(&execution.id, "guide-1", "widget", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    if let Some(snapshot) = usage {
        assert!(db.set_run_cost_snapshot(&execution.id, snapshot).unwrap());
    }
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_runs SET status = 'completed' WHERE id = ?1",
        params![run.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', finished_at = created_at WHERE id = ?1",
        params![execution.id],
    )
    .unwrap();
    (execution.id, run.id)
}

fn guide_usage() -> RunCostSnapshot {
    RunCostSnapshot::builder()
        .model("gpt-6-astra")
        .input_tokens(40_000)
        .output_tokens(1_800)
        .cache_creation_tokens(0)
        .cache_read_tokens(30_000)
        .build()
}

/// An execution bound to something that is not a task, with one measured run.
fn insert_unbound_run(db: &WorkDb, run_id: &str, work_item_id: &str, kind: &str, created: i64) {
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, finished_at, driver)
         VALUES (?1, ?2, ?3, 'completed', ?4, ?5, ?5, 'claude')",
        params![format!("exec_{run_id}"), work_item_id, kind, REPO, created.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens)
         VALUES (?1, ?2, 'worker', 'completed', ?3, 5, 7)",
        params![run_id, format!("exec_{run_id}"), created.to_string()],
    )
    .unwrap();
}

fn set_run_created_at(db: &WorkDb, run_id: &str, created: i64) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET created_at = ?2 WHERE id = ?1",
            params![run_id, created.to_string()],
        )
        .unwrap();
}

fn owner_task_id(db: &WorkDb, execution_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT owner_task_id FROM work_executions WHERE id = ?1",
            params![execution_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn comparison_exists(db: &WorkDb, comparison_id: &str) -> bool {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pr_review_guide_source_comparisons WHERE id = ?1)",
            params![comparison_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn foreign_keys_on(db: &WorkDb) -> bool {
    db.connect()
        .unwrap()
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .unwrap()
}

fn rows_report(db: &WorkDb, since: i64, until: i64) -> boss_protocol::TokenUsageRowsReport {
    let records = db.usage_records_for_window(since, until).unwrap();
    boss_usage_report::build_usage_rows_report(
        &boss_usage_report::UsageRowsQuery::builder()
            .since_epoch_s(since)
            .until_epoch_s(until)
            .generated_at_epoch_s(until)
            .capture_start_epoch_s(0)
            .retention_max_age_secs(14 * 86_400)
            .build(),
        &records,
        None,
    )
}

fn series_report(db: &WorkDb, since: i64, until: i64) -> boss_protocol::TokenUsageSeriesReport {
    let records = db.usage_series_records_for_window(since, until).unwrap();
    boss_usage_report::build_usage_series_report(
        &boss_usage_report::UsageSeriesQuery::builder()
            .since_epoch_s(since)
            .until_epoch_s(until)
            .generated_at_epoch_s(until)
            .capture_start_epoch_s(0)
            .completed_at_start_epoch_s(0)
            .retention_max_age_secs(14 * 86_400)
            .bucket(boss_protocol::UsageBucketWidth::Week)
            .build(),
        &records,
        None,
    )
}

fn series_completed_cost(report: &boss_protocol::TokenUsageSeriesReport) -> (i64, u32) {
    let cells = report.buckets.iter().flat_map(|b| b.cells.iter());
    (
        cells.clone().map(|c| c.tasks_completed_cost.total_tokens).sum(),
        cells.map(|c| c.tasks_completed_cost.runs_total).sum(),
    )
}

fn query_plan(db: &WorkDb, sql: &str) -> String {
    db.connect()
        .unwrap()
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n")
}

#[test]
fn a_completed_review_guide_run_is_in_the_window_and_task_cost_records_with_its_tokens() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let implementation = create_ready_chore_execution(&db, &task);
    db.start_execution_run(&implementation.id, "worker-1", "widget", "lease-0", "ws-0", "/tmp/ws-0")
        .unwrap();
    let (guide_execution, guide_run) = completed_guide_run(&db, &comparison, Some(guide_usage()));

    let window = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(window.len(), 2, "the implementation run and the guide run");
    let guide = window
        .iter()
        .find(|record| record.run_id == guide_run)
        .expect("the guide run is in the window");
    assert_eq!(guide.execution_id, guide_execution);
    assert_eq!(guide.execution_kind, "pr_review_guide");
    assert_eq!(guide.execution_status, "completed");
    assert_eq!(guide.model.as_deref(), Some("gpt-6-astra"));
    assert_eq!(
        (
            guide.input_tokens,
            guide.output_tokens,
            guide.cache_creation_tokens,
            guide.cache_read_tokens
        ),
        (Some(40_000), Some(1_800), Some(0), Some(30_000))
    );
    assert_eq!(
        guide.work_item_id, task,
        "the spend belongs to the task that owns the PR"
    );
    assert_eq!(guide.work_item_name.as_deref(), Some("Fix cursor flicker"));

    let for_task = db.cost_records_for_work_item(&task).unwrap();
    let kinds: Vec<&str> = for_task.iter().map(|record| record.execution_kind.as_str()).collect();
    assert_eq!(kinds, ["chore_implementation", "pr_review_guide"]);
    let mut expected = guide.clone();
    expected.driver = for_task[1].driver.clone();
    assert_eq!(
        for_task[1], expected,
        "both fetches project the guide run identically aside from driver resolution"
    );
    assert_eq!(
        guide.driver.as_deref(),
        Some("codex"),
        "a review guide records its pool driver at allocation"
    );
    assert_eq!(
        for_task[1].driver.as_deref(),
        Some("codex"),
        "the work-item fetch reports the same allocated review-guide driver"
    );
}

#[test]
fn a_review_guide_run_with_no_recorded_usage_is_fetched_with_null_tokens() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let (_, run) = completed_guide_run(&db, &comparison, None);

    for records in [
        db.cost_records_for_window(0, i64::MAX).unwrap(),
        db.cost_records_for_work_item(&task).unwrap(),
    ] {
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].run_id, run);
        assert_eq!(records[0].execution_kind, "pr_review_guide");
        assert_eq!(
            (
                records[0].input_tokens,
                records[0].output_tokens,
                records[0].cache_creation_tokens,
                records[0].cache_read_tokens
            ),
            (None, None, None, None),
            "unknown usage stays NULL, never zero"
        );
    }
}

#[test]
fn runs_of_executions_with_no_task_are_in_the_window_cost_records() {
    let (_dir, db) = open_db();
    insert_unbound_run(&db, "run_answer", "comment_1", "answer_agent", 100);
    insert_unbound_run(&db, "run_triage", "automation_1", "automation_triage", 101);
    // A guide whose comparison row is gone (source retention pruned it).
    insert_unbound_run(&db, "run_orphan_guide", "prgc_pruned", "pr_review_guide", 102);

    let records = db.cost_records_for_window(0, 1_000).unwrap();
    let rows: Vec<(&str, &str, &str)> = records
        .iter()
        .map(|record| {
            (
                record.run_id.as_str(),
                record.execution_kind.as_str(),
                record.work_item_id.as_str(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("run_answer", "answer_agent", "comment_1"),
            ("run_triage", "automation_triage", "automation_1"),
            ("run_orphan_guide", "pr_review_guide", "prgc_pruned"),
        ],
        "a run with no task keeps what its execution binds to"
    );
    for record in &records {
        assert_eq!(record.work_item_name, None, "a run with no task has no task name");
        assert_eq!((record.input_tokens, record.output_tokens), (Some(5), Some(7)));
    }
    assert!(records.iter().all(|record| record.work_item_short_id.is_none()));
}

#[test]
fn another_tasks_review_guide_is_not_charged_to_this_task() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let other = create_active_chore(&db, &create_product(&db), "Unrelated");
    let (_series, other_comparison) = crate::test_support::seed_review_guide_series_for_pr(
        &db,
        &other,
        "https://github.com/acme/widget/pull/10",
        "base",
        "head",
    );
    let (_, run) = completed_guide_run(&db, &comparison, Some(guide_usage()));
    let (_, other_run) = completed_guide_run(&db, &other_comparison, Some(guide_usage()));

    let mine = db.cost_records_for_work_item(&task).unwrap();
    assert_eq!(
        mine.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
        [run.as_str()]
    );
    let theirs = db.cost_records_for_work_item(&other).unwrap();
    assert_eq!(
        theirs.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
        [other_run.as_str()]
    );
}

#[test]
fn usage_records_name_the_owning_task_of_a_review_guide_run_and_count_it_for_that_task() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let (_, in_window) = completed_guide_run(&db, &comparison, Some(guide_usage()));
    let (_, before_window) = completed_guide_run(&db, &comparison, Some(guide_usage()));
    set_run_created_at(&db, &in_window, 1_500);
    set_run_created_at(&db, &before_window, 500);
    insert_unbound_run(&db, "run_orphan_guide", "prgc_pruned", "pr_review_guide", 1_600);

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    let runs: Vec<(&str, &str, Option<&str>)> = records
        .runs
        .iter()
        .map(|run| {
            (
                run.run_id.as_str(),
                run.work_item_id.as_str(),
                run.owning_task_id.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        runs,
        [
            (in_window.as_str(), comparison.as_str(), Some(task.as_str())),
            ("run_orphan_guide", "prgc_pruned", None),
        ]
    );
    assert_eq!(records.runs[0].input_tokens, Some(40_000));

    assert_eq!(records.tasks.len(), 1, "the owning task, and nothing for the orphan");
    assert_eq!(records.tasks[0].task_id, task);
    assert_eq!(
        records.tasks[0].run_count_all_time, 2,
        "both guide runs count toward the task's all-time total"
    );
}

#[test]
fn usage_series_records_pull_a_completed_tasks_review_guide_runs_from_outside_the_window() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let (old_execution, before_window) = completed_guide_run(&db, &comparison, Some(guide_usage()));
    let (late_execution, after_window) = completed_guide_run(&db, &comparison, Some(guide_usage()));
    set_run_created_at(&db, &before_window, 500);
    set_run_created_at(&db, &after_window, 3_000);
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'done', created_at = '400', completed_at = '1800' WHERE id = ?1",
            params![task],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET created_at = '500', finished_at = '600' WHERE id = ?1",
            params![old_execution],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET created_at = '3000', finished_at = '3100' WHERE id = ?1",
            params![late_execution],
        )
        .unwrap();
    }

    // The task completed inside the window; neither guide run was created in it.
    let records = db.usage_series_records_for_window(1_000, 2_000).unwrap();
    let mut run_ids: Vec<&str> = records.runs.iter().map(|run| run.run_id.as_str()).collect();
    run_ids.sort_unstable();
    let mut expected = [before_window.as_str(), after_window.as_str()];
    expected.sort_unstable();
    assert_eq!(run_ids, expected, "the completed task's cost includes its guides");
    assert!(
        records
            .runs
            .iter()
            .all(|run| run.owning_task_id.as_deref() == Some(task.as_str()))
    );

    // A window that contains the guide execution's finish reports it as a
    // finished execution owned by the task.
    let records = db.usage_series_records_for_window(0, 1_000).unwrap();
    let finished: Vec<(&str, &str, Option<&str>)> = records
        .finished_executions
        .iter()
        .map(|exec| {
            (
                exec.execution_id.as_str(),
                exec.execution_kind.as_str(),
                exec.owning_task_id.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        finished,
        [(old_execution.as_str(), "pr_review_guide", Some(task.as_str()))]
    );
    assert!(records.tasks.iter().any(|t| t.task_id == task));
}

/// The owning task is stored on the guide's execution, so the real source
/// retention collector deleting an eligible comparison must not move the
/// run's spend, the task-grouped rows, or the completed-task series cost.
#[test]
fn a_review_guide_runs_task_attribution_survives_source_retention() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let (execution, run) = completed_guide_run(&db, &comparison, Some(guide_usage()));
    let captured_at = boss_engine_utils::epoch_time::now_epoch_secs() - 31 * 24 * 60 * 60;
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'done', created_at = '400', completed_at = '1800' WHERE id = ?1",
            params![task],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET created_at = '500', finished_at = '600' WHERE id = ?1",
            params![execution],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_guide_source_comparisons SET captured_at = ?2 WHERE id = ?1",
            params![comparison, captured_at.to_string()],
        )
        .unwrap();
    }
    set_run_created_at(&db, &run, 500);

    let before_cost = db.cost_records_for_work_item(&task).unwrap();
    assert_eq!(before_cost.len(), 1);
    assert_eq!(before_cost[0].run_id, run);
    assert_eq!(before_cost[0].work_item_id, task);
    let before_rows = rows_report(&db, 0, i64::MAX);
    assert_eq!(before_rows.tasks.len(), 1);
    assert_eq!(before_rows.tasks[0].task_id, task);
    assert_eq!(before_rows.tasks[0].direct.total_tokens, 41_800);
    // (The guide run is Codex: its 30,000 cached tokens are inside its input and count once.)
    assert_eq!(before_rows.tasks[0].direct.runs_total, 1);
    assert_eq!(before_rows.taskless.len(), 0);
    // Completion window excludes the guide run's `created_at`; the extra-run
    // fetch still has to pull it for `tasks_completed_cost`.
    let before_series = series_report(&db, 1_000, 2_000);
    let before_completed = series_completed_cost(&before_series);
    assert_eq!(before_completed, (41_800, 1));

    assert!(foreign_keys_on(&db), "prune must run with foreign keys on");
    db.prune_pr_review_guide_sources(crate::review_guide_sources::SourceRetentionPolicy::default())
        .unwrap();
    assert!(
        !comparison_exists(&db, &comparison),
        "an aged comparison on a done task with no versions or attempts is collected"
    );

    assert_eq!(db.cost_records_for_work_item(&task).unwrap(), before_cost);
    let after_rows = rows_report(&db, 0, i64::MAX);
    assert_eq!(after_rows.tasks[0].task_id, before_rows.tasks[0].task_id);
    assert_eq!(after_rows.tasks[0].direct, before_rows.tasks[0].direct);
    assert_eq!(after_rows.tasks[0].executions.len(), 1);
    assert_eq!(after_rows.tasks[0].executions[0].kind, "pr_review_guide");
    assert_eq!(after_rows.taskless.len(), 0);
    let after_usage = db.usage_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(after_usage.runs[0].run_id, run);
    assert_eq!(after_usage.runs[0].owning_task_id.as_deref(), Some(task.as_str()));
    assert_eq!(after_usage.tasks[0].run_count_all_time, 1);
    assert_eq!(
        series_completed_cost(&series_report(&db, 1_000, 2_000)),
        before_completed
    );
}

/// Transient recovery clones a stalled guide into a new `ready` row; the
/// successor must keep the stored owner so its runs still charge the root.
#[test]
fn a_resumed_review_guide_execution_keeps_the_owning_task() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let predecessor = db.create_pr_review_guide_execution(&comparison, REPO).unwrap();
    assert_eq!(owner_task_id(&db, &predecessor.id).as_deref(), Some(task.as_str()));

    let successor = db
        .request_resume_execution(&predecessor.id, 1, 0, "transient API failure")
        .unwrap()
        .expect("a stalled guide is resumable");
    assert_ne!(successor.id, predecessor.id);
    assert_eq!(successor.work_item_id, comparison);
    assert_eq!(owner_task_id(&db, &successor.id).as_deref(), Some(task.as_str()));

    let (_, run) = db
        .start_execution_run(&successor.id, "guide-1", "widget", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    assert!(db.set_run_cost_snapshot(&successor.id, guide_usage()).unwrap());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET status = 'completed' WHERE id = ?1",
            params![run.id],
        )
        .unwrap();

    let for_task = db.cost_records_for_work_item(&task).unwrap();
    assert_eq!(for_task.len(), 1);
    assert_eq!(for_task[0].run_id, run.id);
    assert_eq!(for_task[0].execution_id, successor.id);
    assert_eq!(for_task[0].execution_kind, "pr_review_guide");
    assert_eq!(for_task[0].work_item_id, task);
    assert_eq!(
        (
            for_task[0].input_tokens,
            for_task[0].output_tokens,
            for_task[0].cache_read_tokens
        ),
        (Some(40_000), Some(1_800), Some(30_000))
    );

    let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
    let successor_run = usage
        .runs
        .iter()
        .find(|record| record.run_id == run.id)
        .expect("the successor's run is in the window");
    assert_eq!(successor_run.work_item_id, comparison);
    assert_eq!(successor_run.owning_task_id.as_deref(), Some(task.as_str()));
    assert_eq!(usage.tasks.len(), 1);
    assert_eq!(usage.tasks[0].task_id, task);
}

/// A database from before the column: the migration fills the owner for
/// guide executions whose comparison still exists.
#[test]
fn the_owner_migration_backfills_guide_executions_from_their_comparisons() {
    let (_dir, db) = open_db();
    let (task, comparison) = task_with_guide_series(&db, "Fix cursor flicker");
    let (execution, _) = completed_guide_run(&db, &comparison, Some(guide_usage()));
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET owner_task_id = NULL WHERE id = ?1",
        params![execution],
    )
    .unwrap();
    migrate_execution_owner_task(&conn).unwrap();
    let owner: Option<String> = conn
        .query_row(
            "SELECT owner_task_id FROM work_executions WHERE id = ?1",
            params![execution],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owner.as_deref(), Some(task.as_str()));
}

/// Plan lines that walk a whole base table, by the aliases the fetches use.
fn full_table_scans(plan: &str) -> Vec<&str> {
    const ALIASES: [&str; 3] = ["we", "wr", "t"];
    plan.lines()
        .map(str::trim)
        .filter(|line| {
            line.strip_prefix("SCAN ")
                .and_then(|rest| rest.split_whitespace().next())
                .is_some_and(|alias| ALIASES.contains(&alias))
        })
        .collect()
}

/// The owner lookup must stay a primary-key probe per run, and the reverse
/// (a task's guide comparisons) an index seek: neither may walk a table.
#[test]
fn the_guide_owner_joins_and_the_per_task_fetches_seek_indexes() {
    let (_dir, db) = open_db();
    let source = cost_record_source();

    let window = query_plan(
        &db,
        &format!(
            "SELECT {COST_RECORD_COLUMNS} FROM {source}
             WHERE CAST(wr.created_at AS INTEGER) >= 1 AND CAST(wr.created_at AS INTEGER) < 2"
        ),
    );
    assert!(
        window.contains("work_runs_created_at_idx"),
        "the window read must use the expression index, plan was:\n{window}"
    );

    let owned = execution_owned_by_any_sql("'[\"t\"]'");
    let for_task = query_plan(
        &db,
        &format!("SELECT {COST_RECORD_COLUMNS} FROM {source} WHERE {owned}"),
    );
    let task_columns = usage_task_columns();
    let task_run_count = query_plan(
        &db,
        &format!(
            "SELECT {task_columns} FROM tasks t LEFT JOIN products p ON p.id = t.product_id LEFT JOIN projects pr ON pr.id = t.project_id WHERE t.id = 't'"
        ),
    );
    for (name, plan) in [
        ("window", &window),
        ("per-task", &for_task),
        ("task run count", &task_run_count),
    ] {
        let scans = full_table_scans(plan);
        assert!(
            scans.is_empty(),
            "the {name} fetch walks a table: {scans:?}; plan was:\n{plan}"
        );
    }
}

fn insert_duration_execution(
    db: &WorkDb,
    execution_id: &str,
    work_item_id: &str,
    status: &str,
    times: (i64, Option<i64>, Option<i64>),
    driver: Option<&str>,
) {
    let (created, started, finished) = times;
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at, finished_at, driver)
         VALUES (?1, ?2, 'chore_implementation', ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            execution_id,
            work_item_id,
            status,
            REPO,
            created.to_string(),
            started.map(|v| v.to_string()),
            finished.map(|v| v.to_string()),
            driver,
        ],
    )
    .unwrap();
}

fn insert_duration_run(db: &WorkDb, run_id: &str, execution_id: &str, created: i64, active_ms: Option<i64>) {
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, agent_active_ms)
         VALUES (?1, ?2, 'worker', 'completed', ?3, ?4)",
        params![run_id, execution_id, created.to_string(), active_ms],
    )
    .unwrap();
}

#[test]
fn duration_selects_executions_by_first_start_including_no_token_runs() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_active_chore(&db, &product, "duration");
    insert_duration_execution(
        &db,
        "in_window",
        &task,
        "completed",
        (1_100, Some(1_100), Some(1_160)),
        Some("claude"),
    );
    insert_duration_run(&db, "run_in", "in_window", 5_000, Some(1_000));
    insert_duration_execution(
        &db,
        "no_runs",
        &task,
        "failed",
        (1_200, Some(1_200), Some(1_230)),
        Some("codex"),
    );
    insert_duration_execution(
        &db,
        "outside",
        &task,
        "completed",
        (3_000, Some(3_000), Some(3_010)),
        Some("claude"),
    );
    insert_duration_run(&db, "run_out", "outside", 1_150, Some(9_000));
    insert_duration_execution(&db, "never", &task, "failed", (1_150, None, None), Some("claude"));

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    let mut ids: Vec<_> = records
        .duration_executions
        .iter()
        .map(|e| e.execution_id.as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["in_window", "never", "no_runs"]);
    assert!(
        records.runs.iter().all(|run| run.run_id != "run_in"),
        "a run created outside the token window is not a token row"
    );
    let duration_run_ids: Vec<_> = records.duration_runs.iter().map(|r| r.run_id.as_str()).collect();
    assert_eq!(duration_run_ids, ["run_in"]);
    assert_eq!(records.duration_runs[0].agent_active_ms, Some(1_000));

    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(1_000)
        .until_epoch_s(2_000)
        .generated_at_epoch_s(4_000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
    let duration = report.duration.expect("duration section");
    assert_eq!(duration.wall.coverage.measured, 2);
    assert_eq!(duration.wall.coverage.never_started, 1);
    assert_eq!(duration.wall.median_ms, Some(45_000.0));
    assert_eq!(duration.complete_active.coverage.measured, 0);
    assert_eq!(duration.complete_active.coverage.partial, 1);
    assert!(duration.complete_active.median_ms.is_none());
    assert_eq!(duration.complete_active.partial_sum_ms, Some(1_000));
    assert!(
        duration
            .notes
            .iter()
            .any(|n| n.code == boss_usage_report::duration::note::ACTIVE_COMPLETENESS_UNPROVEN)
    );
}

#[test]
fn duration_follows_multi_run_resumed_unfinished_and_invalid_executions() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_active_chore(&db, &product, "resume");
    insert_duration_execution(
        &db,
        "resume",
        &task,
        "completed",
        (1_100, Some(1_100), Some(1_800)),
        Some("claude"),
    );
    insert_duration_run(&db, "first", "resume", 1_100, Some(100));
    insert_duration_run(&db, "again", "resume", 1_700, Some(250));
    insert_duration_execution(
        &db,
        "live",
        &task,
        "running",
        (1_400, Some(1_400), None),
        Some("claude"),
    );
    insert_duration_run(&db, "live_run", "live", 1_400, Some(50));
    insert_duration_execution(
        &db,
        "bad",
        &task,
        "completed",
        (1_500, Some(1_500), Some(1_100)),
        Some("claude"),
    );

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(1_000)
        .until_epoch_s(2_000)
        .generated_at_epoch_s(2_000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    let duration = boss_usage_report::build_usage_rows_report(&query, &records, None)
        .duration
        .unwrap();
    assert_eq!(duration.wall.coverage.measured, 1);
    assert_eq!(duration.wall.median_ms, Some(700_000.0));
    assert_eq!(duration.complete_active.coverage.measured, 0);
    assert_eq!(duration.complete_active.coverage.partial, 1);
    assert!(duration.complete_active.median_ms.is_none());
    assert_eq!(duration.complete_active.partial_sum_ms, Some(350));
    assert_eq!(duration.wall.coverage.censored, 1);
    assert_eq!(duration.censored_age.median_ms, Some(600_000.0));
    assert_eq!(duration.wall.coverage.invalid, 1);
}

#[test]
fn duration_window_query_seeks_expression_index_and_upgrades_existing_db() {
    let (dir, db) = open_db();
    let sql = crate::cost_report_db::duration_window_sql();
    let conn = db.connect().unwrap();
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let plan = stmt
        .query_map(params![1_000_i64, 2_000_i64], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    drop(stmt);
    drop(conn);
    assert!(
        plan.contains("work_executions_duration_window_idx"),
        "duration_window_sql must seek work_executions_duration_window_idx; plan was:\n{plan}"
    );
    let scans = full_table_scans(&plan);
    assert!(
        scans.is_empty(),
        "duration_window_sql must not full-scan a table: {scans:?}; plan was:\n{plan}"
    );

    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(&format!(
            "DROP INDEX work_executions_duration_window_idx;
             DELETE FROM schema_migrations WHERE id = '{}';",
            crate::cost_report_db::DURATION_WINDOW_INDEX_MIGRATION_ID,
        ))
        .unwrap();
    }
    drop(db);
    let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
    let conn = upgraded.connect().unwrap();
    let restored: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'work_executions_duration_window_idx')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        restored, 1,
        "reopening WorkDb must restore work_executions_duration_window_idx"
    );
    drop(dir);
}
