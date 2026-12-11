//! Database cost-report tests.

use super::*;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use boss_protocol::CreateRunInput;

pub(super) fn create_run(db: &WorkDb, execution_id: &str, status: &str) -> String {
    db.create_run(
        CreateRunInput::builder()
            .agent_id("worker-1")
            .execution_id(execution_id)
            .status(status)
            .build(),
    )
    .unwrap()
    .id
}

pub(super) fn set_tokens(db: &WorkDb, run_id: &str, input_tokens: i64, output_tokens: i64) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs
             SET input_tokens = ?1, output_tokens = ?2, cache_creation_tokens = 0, cache_read_tokens = 0
             WHERE id = ?3",
            params![input_tokens, output_tokens, run_id],
        )
        .unwrap();
}

fn projected_reason(run: &UsageRunRecord) -> String {
    boss_usage_report::classify_end_reason(boss_usage_report::EndReasonInput {
        execution_status: &run.execution_status,
        run_done_outcome: run.execution_run_done_outcome.as_deref(),
        error_text: run.execution_error_text.as_deref(),
        abandon_reason: run.execution_abandon_reason.as_deref(),
        execution_started: run.execution_started_at_epoch_s.is_some(),
        launch_failed: run.execution_launch_failed,
    })
    .value
    .to_owned()
}

#[test]
fn cancellation_writers_preserve_provenance_without_failure_badges() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    for (reason, expected) in [
        (
            "start from the board refused: host ineligible",
            "cancelled:board_start_refused",
        ),
        (
            "pause-only forced dispatch refused: not paused",
            "cancelled:pause_refused",
        ),
        (
            "--host only applies to a queued execution",
            "cancelled:host_flag_not_queued",
        ),
        ("parked", "cancelled:parked"),
        ("parent PR merged", "cancelled:parent_pr_merged"),
        (
            "requested host dispatch failed during lease: timeout",
            "cancelled:requested_host_failed",
        ),
        ("explicit cancel", "cancelled:explicit"),
    ] {
        let chore = create_test_chore(&db, &product, reason);
        let execution = create_ready_chore_execution(&db, &chore.id);
        // A parked revision can retain its PR without ever starting a run;
        // series attributes that distinct PR by the execution's end reason.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        let cancelled = db
            .cancel_execution_with(
                &execution.id,
                crate::CancelExecutionOpts {
                    reason: Some(reason.to_owned()),
                    queued_only: true,
                    record_failure_reason: false,
                },
            )
            .unwrap();
        assert_eq!(cancelled.last_error, None);
        // No run exists: the series execution projection must still carry the reason.
        let records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
        let exec = records
            .finished_executions
            .iter()
            .find(|e| e.execution_id == execution.id)
            .unwrap();
        assert_eq!(exec.execution_error_text.as_deref(), Some(reason));
        let query = boss_usage_report::UsageSeriesQuery::builder()
            .since_epoch_s(0)
            .until_epoch_s(4_000_000_000)
            .generated_at_epoch_s(4_000_000_000)
            .capture_start_epoch_s(0)
            .completed_at_start_epoch_s(0)
            .retention_max_age_secs(86_400)
            .bucket(boss_protocol::UsageBucketWidth::Week)
            .group_by(boss_protocol::UsageDimension::EndReason)
            .build();
        let report = boss_usage_report::build_usage_series_report(&query, &records, None);
        assert!(
            report.groups.iter().any(|g| g == expected),
            "missing {expected}: {:?}",
            report.groups
        );
    }
    for (demote, expected) in [(false, "cancelled:task_changed"), (true, "cancelled:explicit_stop")] {
        let chore = create_test_chore(&db, &product, expected);
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        if demote {
            assert!(db.cancel_running_execution_and_demote_task(&execution.id).unwrap().0);
        } else {
            assert!(db.cancel_running_execution(&execution.id).unwrap());
        }
        let records = db.usage_records_for_window(0, i64::MAX).unwrap();
        let run = records.runs.iter().find(|r| r.execution_id == execution.id).unwrap();
        assert_eq!(projected_reason(run), expected);
        assert_eq!(db.get_execution(&execution.id).unwrap().last_error, None);
    }
    let audit_cancel_rows: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE property = 'execution_cancelled'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        audit_cancel_rows, 0,
        "cancel provenance must live on work_executions.cancel_reason, never task_status_audit"
    );
    // Error-free executions must project execution_error_text as None, not Some("").
    let clean_chore = create_test_chore(&db, &product, "error-free");
    let clean_exec = create_ready_chore_execution(&db, &clean_chore.id);
    db.start_execution_run(&clean_exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', finished_at = '5000' WHERE id = ?1",
            [&clean_exec.id],
        )
        .unwrap();
    let row_records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let clean_run = row_records
        .runs
        .iter()
        .find(|r| r.execution_id == clean_exec.id)
        .unwrap();
    assert_eq!(clean_run.execution_error_text, None);
    let series_records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
    let clean_series_exec = series_records
        .finished_executions
        .iter()
        .find(|e| e.execution_id == clean_exec.id)
        .unwrap();
    assert_eq!(clean_series_exec.execution_error_text, None);
}

#[test]
fn engine_cancel_writers_project_distinct_end_reasons() {
    let (_dir, db) = open_db();
    let product = create_product(&db);

    // 1. Live execution cancelled when a dependency blocks its work item.
    let prereq = create_test_chore(&db, &product, "prerequisite");
    let dependent = create_test_chore(&db, &product, "dependent");
    let dep_exec = create_ready_chore_execution(&db, &dependent.id);
    db.start_execution_run(&dep_exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();
    let row_records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let dep_run = row_records.runs.iter().find(|r| r.execution_id == dep_exec.id).unwrap();
    assert_eq!(projected_reason(dep_run), "cancelled:dependency_blocked");

    // 2. Never-started remediation execution bulk-cancelled on tombstone.
    let tomb_task = create_test_chore(&db, &product, "orphaned remediation");
    let tomb_exec = create_ready_chore_execution(&db, &tomb_task.id);
    db.test_tombstone_orphaned_remediation(&tomb_task.id).unwrap();
    let series_records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
    let tomb_series_exec = series_records
        .finished_executions
        .iter()
        .find(|e| e.execution_id == tomb_exec.id)
        .unwrap();
    assert_eq!(
        tomb_series_exec.execution_error_text.as_deref(),
        Some("remediation tombstoned")
    );
    let tomb_reason = boss_usage_report::classify_end_reason(
        boss_usage_report::EndReasonInput::builder()
            .execution_status(&tomb_series_exec.execution_status)
            .maybe_run_done_outcome(tomb_series_exec.execution_run_done_outcome.as_deref())
            .maybe_error_text(tomb_series_exec.execution_error_text.as_deref())
            .maybe_abandon_reason(tomb_series_exec.execution_abandon_reason.as_deref())
            .execution_started(tomb_series_exec.execution_started_at_epoch_s.is_some())
            .launch_failed(tomb_series_exec.execution_launch_failed)
            .build(),
    );
    assert_eq!(tomb_reason.value, "cancelled:remediation_tombstoned");

    // 3. Review-guide attempt execution cancelled by supersede re-request.
    let root = create_test_chore(&db, &product, "guide root");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = 'https://github.com/acme/widget.git' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
    let (series_id, comparison_id) = crate::test_support::seed_review_guide_series(&db, &root.id);
    let first_attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    let guide_exec = db
        .create_pr_review_guide_execution(&comparison_id, "acme/widget")
        .unwrap();
    db.bind_pr_review_guide_attempt_execution(&first_attempt.id, &guide_exec.id)
        .unwrap();
    db.retry_pr_review_guide(&root.id, None, "review-guide-v1").unwrap();
    let series_records = db.usage_series_records_for_window(0, i64::MAX).unwrap();
    let guide_series_exec = series_records
        .finished_executions
        .iter()
        .find(|e| e.execution_id == guide_exec.id)
        .unwrap();
    assert_eq!(
        guide_series_exec.execution_error_text.as_deref(),
        Some("review guide superseded")
    );
    let guide_reason = boss_usage_report::classify_end_reason(
        boss_usage_report::EndReasonInput::builder()
            .execution_status(&guide_series_exec.execution_status)
            .maybe_run_done_outcome(guide_series_exec.execution_run_done_outcome.as_deref())
            .maybe_error_text(guide_series_exec.execution_error_text.as_deref())
            .maybe_abandon_reason(guide_series_exec.execution_abandon_reason.as_deref())
            .execution_started(guide_series_exec.execution_started_at_epoch_s.is_some())
            .launch_failed(guide_series_exec.execution_launch_failed)
            .build(),
    );
    assert_eq!(guide_reason.value, "cancelled:review_guide_superseded");
}

#[test]
fn fatal_driver_writer_projects_driver_error_end_reason() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "fatal driver");
    let execution = create_ready_chore_execution(&db, &chore.id);
    db.start_execution_run(&execution.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.fail_pane_parked_execution(
        &execution.id,
        "driver reported terminal error: Fatal error: {\"type\":\"error\",\"status\":400}",
    )
    .unwrap();
    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(projected_reason(&records.runs[0]), "failed:driver_error");
}

#[test]
fn all_runs_share_latest_execution_error_and_legacy_launch_failure() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "two runs");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let first = create_run(&db, &execution.id, "failed");
    let second = create_run(&db, &execution.id, "failed");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_runs SET created_at = '1000', error_text = 'progression-run-timeout: old' WHERE id = ?1",
        [&first],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_runs SET created_at = '1500', error_text = 'driver reported terminal error: fatal' WHERE id = ?1",
        [&second],
    )
    .unwrap();
    conn.execute("UPDATE work_executions SET status = 'failed', started_at = '900', finished_at = '1800', last_error = NULL WHERE id = ?1", [&execution.id]).unwrap();
    drop(conn);
    let records = db.usage_records_for_window(0, 2000).unwrap();
    assert_eq!(records.runs.len(), 2);
    for run in &records.runs {
        assert_eq!(projected_reason(run), "failed:driver_error");
    }
    let series = db.usage_series_records_for_window(0, 2000).unwrap();
    assert_eq!(
        series.finished_executions[0].execution_error_text,
        records.runs[0].execution_error_text
    );
    let conn = db.connect().unwrap();
    conn.execute("UPDATE work_runs SET error_text = ' ' WHERE id = ?1", [&second])
        .unwrap();
    conn.execute(
        "UPDATE work_executions SET started_at = NULL, launch_failed = 0 WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    drop(conn);
    let records = db.usage_records_for_window(0, 2000).unwrap();
    for run in &records.runs {
        assert!(run.execution_launch_failed);
        assert_eq!(
            run.execution_error_text.as_deref(),
            Some("progression-run-timeout: old")
        );
    }
}

#[test]
fn pre_window_live_peer_is_reported_without_counting_its_tokens() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "item", &product, "chore", None);
    for (id, created) in [("old", 500), ("new", 1500), ("legacy", 400), ("legacy_closed_run", 300)] {
        insert_run(&conn, &format!("run_{id}"), id, "item", "chore_implementation", created);
        conn.execute("UPDATE work_executions SET started_at = created_at WHERE id = ?1", [id])
            .unwrap();
    }
    conn.execute("UPDATE work_executions SET status = 'running' WHERE id = 'old'", [])
        .unwrap();
    conn.execute("UPDATE work_executions SET finished_at = '1800' WHERE id = 'new'", [])
        .unwrap();
    conn.execute(
        "UPDATE work_runs SET finished_at = '600' WHERE execution_id = 'legacy_closed_run'",
        [],
    )
    .unwrap();
    drop(conn);
    let records = db.usage_records_for_window(1000, 2000).unwrap();
    assert_eq!(records.runs.len(), 1);
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(1000)
        .until_epoch_s(2000)
        .generated_at_epoch_s(2000)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(86_400)
        .build();
    let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
    assert_eq!(report.overall.runs_total, 1);
    let run = &report.tasks[0].executions[0].runs[0];
    let overlap = run
        .caveats
        .iter()
        .find(|c| c.code == boss_usage_report::caveat::OVERLAPPING_EXECUTION)
        .unwrap();
    assert_eq!(overlap.detail.as_deref(), Some("old"));
    let series = db.usage_series_records_for_window(1000, 2000).unwrap();
    let query = boss_usage_report::UsageSeriesQuery::builder()
        .since_epoch_s(1000)
        .until_epoch_s(2000)
        .generated_at_epoch_s(2000)
        .capture_start_epoch_s(0)
        .completed_at_start_epoch_s(0)
        .retention_max_age_secs(86_400)
        .bucket(boss_protocol::UsageBucketWidth::Hour)
        .build();
    let report = boss_usage_report::build_usage_series_report(&query, &series, None);
    assert_eq!(
        report
            .buckets
            .iter()
            .flat_map(|b| &b.cells)
            .map(|c| c.measurement.runs_total)
            .sum::<u32>(),
        1
    );
    assert!(
        report
            .coverage
            .by_caveat
            .iter()
            .any(|c| c.code == boss_usage_report::caveat::OVERLAPPING_EXECUTION && c.runs == 1)
    );
}

#[test]
fn cost_records_for_work_item_joins_task_and_execution_context() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let task = create_test_chore(&db, &product_id, "Fix cursor flicker");
    let execution = create_ready_chore_execution(&db, &task.id);

    let measured_run = create_run(&db, &execution.id, "completed");
    set_tokens(&db, &measured_run, 100, 50);
    // No tokens set — stays NULL, exercising the unmeasured path.
    create_run(&db, &execution.id, "orphaned");

    let records = db.cost_records_for_work_item(&task.id).expect("query succeeds");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].work_item_name.as_deref(), Some("Fix cursor flicker"));
    assert_eq!(records[0].execution_kind, "chore_implementation");
    assert_eq!(records[0].input_tokens, Some(100));
    assert_eq!(records[1].input_tokens, None);
}

#[test]
fn cost_records_for_window_filters_by_created_at() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let task = create_test_chore(&db, &product_id, "Fix cursor flicker");
    let execution = create_ready_chore_execution(&db, &task.id);
    let run_id = create_run(&db, &execution.id, "completed");
    set_tokens(&db, &run_id, 10, 0);

    let created_at: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT CAST(created_at AS INTEGER) FROM work_runs WHERE id = ?1",
            params![run_id],
            |r| r.get(0),
        )
        .unwrap();

    let inside = db
        .cost_records_for_window(created_at, created_at + 1)
        .expect("query succeeds");
    assert_eq!(inside.len(), 1);

    let outside = db
        .cost_records_for_window(created_at + 1, created_at + 100)
        .expect("query succeeds");
    assert!(outside.is_empty());
}
// ── usage rows projection ─────────────────────────────────────────────

fn insert_task(conn: &Connection, id: &str, product_id: &str, kind: &str, parent: Option<&str>) {
    conn.execute(
        "INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, parent_task_id)
         VALUES (?1, ?2, ?3, ?1, 'done', '1', '1', ?4)",
        params![id, product_id, kind, parent],
    )
    .unwrap();
}

fn insert_run(conn: &Connection, run_id: &str, execution_id: &str, work_item_id: &str, kind: &str, created: i64) {
    insert_run_with_driver(conn, run_id, execution_id, work_item_id, kind, created, Some("claude"));
}

fn insert_run_with_driver(
    conn: &Connection,
    run_id: &str,
    execution_id: &str,
    work_item_id: &str,
    kind: &str,
    created: i64,
    driver: Option<&str>,
) {
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver, model)
         VALUES (?1, ?2, ?3, 'completed', 'https://example.test/repo', ?4, ?5, 'opus')",
        params![execution_id, work_item_id, kind, created.to_string(), driver],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens)
         VALUES (?1, ?2, 'worker', 'completed', ?3, 5, 7)",
        params![run_id, execution_id, created.to_string()],
    )
    .unwrap();
}

#[test]
fn cost_records_with_revisions_fold_in_every_revision_of_the_chain_and_nothing_else() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "root", &product_id, "chore", None);
    insert_task(&conn, "rev_a", &product_id, "revision", Some("root"));
    // Legacy nesting: a revision parented to a revision is still in the chain.
    insert_task(&conn, "rev_b", &product_id, "revision", Some("rev_a"));
    insert_task(&conn, "other", &product_id, "chore", None);
    insert_run(&conn, "run_root", "exec_root", "root", "chore_implementation", 100);
    insert_run(
        &conn,
        "run_rev_a",
        "exec_rev_a",
        "rev_a",
        "revision_implementation",
        200,
    );
    insert_run(
        &conn,
        "run_rev_b",
        "exec_rev_b",
        "rev_b",
        "revision_implementation",
        300,
    );
    insert_run(&conn, "run_other", "exec_other", "other", "chore_implementation", 400);
    drop(conn);

    let (records, revisions) = db.cost_records_for_work_item_with_revisions("root").unwrap();
    let run_ids: Vec<&str> = records.iter().map(|record| record.run_id.as_str()).collect();
    assert_eq!(run_ids, ["run_root", "run_rev_a", "run_rev_b"]);
    assert_eq!(revisions, 2);

    let direct = db.cost_records_for_work_item("root").unwrap();
    assert_eq!(direct.len(), 1, "the direct fetch is unchanged");

    let (leaf, leaf_revisions) = db.cost_records_for_work_item_with_revisions("rev_b").unwrap();
    assert_eq!(leaf.len(), 1, "a revision's own cost does not pull in its parent");
    assert_eq!(leaf_revisions, 0);
}

#[test]
fn cost_records_with_revisions_count_tombstoned_revisions_and_descendants() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "root", &product_id, "chore", None);
    insert_task(&conn, "rev_tombstoned", &product_id, "revision", Some("root"));
    insert_task(&conn, "rev_nested", &product_id, "revision", Some("rev_tombstoned"));
    conn.execute("UPDATE tasks SET deleted_at = '9' WHERE id = 'rev_tombstoned'", [])
        .unwrap();
    insert_run(&conn, "run_root", "exec_root", "root", "chore_implementation", 100);
    insert_run(
        &conn,
        "run_tombstoned",
        "exec_tombstoned",
        "rev_tombstoned",
        "revision_implementation",
        200,
    );
    insert_run(
        &conn,
        "run_nested",
        "exec_nested",
        "rev_nested",
        "revision_implementation",
        300,
    );
    drop(conn);

    let (records, revisions) = db.cost_records_for_work_item_with_revisions("root").unwrap();
    let run_ids: Vec<&str> = records.iter().map(|record| record.run_id.as_str()).collect();
    assert_eq!(run_ids, ["run_root", "run_tombstoned", "run_nested"]);
    assert_eq!(revisions, 2);
}

#[test]
fn usage_records_keep_taskless_executions_and_carry_every_chain_root() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "root", &product_id, "chore", None);
    insert_task(&conn, "rev_a", &product_id, "revision", Some("root"));
    // Legacy nesting: a revision parented to a revision still resolves to the root.
    insert_task(&conn, "rev_b", &product_id, "revision", Some("rev_a"));
    insert_run(
        &conn,
        "run_root_old",
        "exec_root_old",
        "root",
        "chore_implementation",
        100,
    );
    insert_run(
        &conn,
        "run_rev_b",
        "exec_rev_b",
        "rev_b",
        "revision_implementation",
        2_000,
    );
    insert_run(
        &conn,
        "run_guide",
        "exec_guide",
        "comparison_1",
        "pr_review_guide",
        2_001,
    );
    drop(conn);

    let records = db.usage_records_for_window(1_000, 3_000).unwrap();
    let run_ids: Vec<&str> = records.runs.iter().map(|run| run.run_id.as_str()).collect();
    assert_eq!(run_ids, ["run_rev_b", "run_guide"], "the old run is outside the window");

    let guide = records.runs.iter().find(|run| run.run_id == "run_guide").unwrap();
    assert_eq!(guide.work_item_id, "comparison_1");
    assert_eq!(guide.driver, RecordedDriver::LaunchTuple("claude".into()));
    assert_eq!(guide.input_tokens, Some(5));
    assert_eq!(guide.cache_creation_tokens, None, "an unset class stays NULL");

    let task_ids: Vec<&str> = records.tasks.iter().map(|task| task.task_id.as_str()).collect();
    assert_eq!(
        task_ids,
        ["rev_b", "root"],
        "the revision's task and its chain root, and nothing for the taskless execution"
    );
    let rev = records.tasks.iter().find(|task| task.task_id == "rev_b").unwrap();
    assert_eq!(rev.chain_root_id, "root");
    let root = records.tasks.iter().find(|task| task.task_id == "root").unwrap();
    assert_eq!(root.chain_root_id, "root");
    assert_eq!(
        root.run_count_all_time, 1,
        "the root's run is outside the window but counted"
    );
    assert_eq!(rev.run_count_all_time, 1);
}

#[test]
fn a_launch_tuple_driver_wins_over_the_current_task_pin() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "t", &product_id, "chore", None);
    conn.execute("UPDATE tasks SET driver = 'codex' WHERE id = 't'", [])
        .unwrap();
    insert_run_with_driver(
        &conn,
        "run_launch",
        "exec_launch",
        "t",
        "chore_implementation",
        1_500,
        Some("claude"),
    );
    drop(conn);

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    assert_eq!(records.runs.len(), 1);
    assert_eq!(records.runs[0].driver, RecordedDriver::LaunchTuple("claude".into()));
}

#[test]
fn a_null_launch_tuple_resolves_from_the_task_pin() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "t", &product_id, "chore", None);
    conn.execute("UPDATE tasks SET driver = 'codex' WHERE id = 't'", [])
        .unwrap();
    insert_run_with_driver(
        &conn,
        "run_resolved",
        "exec_resolved",
        "t",
        "chore_implementation",
        1_500,
        None,
    );
    conn.execute(
        "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens)
         VALUES ('run_resolved_2', 'exec_resolved', 'worker', 'completed', '1600', 5, 7)",
        [],
    )
    .unwrap();
    drop(conn);

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    assert_eq!(records.runs.len(), 2);
    for run in &records.runs {
        assert_eq!(run.driver, RecordedDriver::Resolved("codex".into()));
    }
}

#[test]
fn null_launch_tuples_resolve_in_one_batch_across_distinct_pins() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "t_codex", &product_id, "chore", None);
    insert_task(&conn, "t_claude", &product_id, "chore", None);
    insert_task(&conn, "t_default", &product_id, "chore", None);
    conn.execute("UPDATE tasks SET driver = 'codex' WHERE id = 't_codex'", [])
        .unwrap();
    conn.execute("UPDATE tasks SET driver = 'claude' WHERE id = 't_claude'", [])
        .unwrap();
    insert_run_with_driver(
        &conn,
        "run_codex",
        "exec_codex",
        "t_codex",
        "chore_implementation",
        1_500,
        None,
    );
    insert_run_with_driver(
        &conn,
        "run_claude",
        "exec_claude",
        "t_claude",
        "chore_implementation",
        1_510,
        None,
    );
    insert_run_with_driver(
        &conn,
        "run_default",
        "exec_default",
        "t_default",
        "chore_implementation",
        1_520,
        None,
    );
    drop(conn);

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    assert_eq!(records.runs.len(), 3);
    let driver_of = |id: &str| {
        records
            .runs
            .iter()
            .find(|run| run.run_id == id)
            .map(|run| run.driver.clone())
            .unwrap()
    };
    assert_eq!(driver_of("run_codex"), RecordedDriver::Resolved("codex".into()));
    assert_eq!(driver_of("run_claude"), RecordedDriver::Resolved("claude".into()));
    assert_eq!(
        driver_of("run_default"),
        RecordedDriver::Resolved(boss_engine_effort::ENGINE_DEFAULT_DRIVER.into())
    );
}

#[test]
fn a_null_launch_tuple_that_cannot_resolve_stays_unknown() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    insert_run_with_driver(
        &conn,
        "run_unknown",
        "exec_unknown",
        "not_a_task",
        "progression",
        1_500,
        None,
    );
    drop(conn);

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    assert_eq!(records.runs.len(), 1);
    assert_eq!(records.runs[0].driver, RecordedDriver::Unknown);
}

#[test]
fn an_unrecognised_execution_kind_with_null_driver_does_not_fail_the_window() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "t", &product_id, "chore", None);
    insert_run_with_driver(
        &conn,
        "run_task_unknown_kind",
        "exec_task_unknown_kind",
        "t",
        "kind_from_another_build",
        1_500,
        None,
    );
    insert_run_with_driver(
        &conn,
        "run_taskless_unknown_kind",
        "exec_taskless_unknown_kind",
        "not_a_task",
        "kind_from_another_build",
        1_501,
        None,
    );
    drop(conn);

    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    assert_eq!(records.runs.len(), 2);
    for run in &records.runs {
        assert_eq!(run.driver, RecordedDriver::Unknown);
    }
}

#[test]
fn usage_window_is_half_open_on_run_creation() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "t", &product_id, "chore", None);
    insert_run(&conn, "at_since", "e1", "t", "chore_implementation", 1_000);
    insert_run(&conn, "at_until", "e2", "t", "chore_implementation", 2_000);
    drop(conn);
    let records = db.usage_records_for_window(1_000, 2_000).unwrap();
    assert_eq!(records.runs.len(), 1);
    assert_eq!(records.runs[0].run_id, "at_since");
}

#[test]
fn the_window_predicate_seeks_the_created_at_index() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    let run_source = usage_run_source();
    let plan: String = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN SELECT {run_columns}
             FROM {run_source}
             WHERE CAST(wr.created_at AS INTEGER) >= 1 AND CAST(wr.created_at AS INTEGER) < 2",
            run_columns = *USAGE_RUN_COLUMNS
        ))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(
        plan.contains("work_runs_created_at_idx"),
        "the window read must use the expression index, plan was:\n{plan}"
    );
}

#[test]
fn a_database_without_the_created_at_index_gains_it_on_open() {
    let (dir, db) = open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        let migration_id = crate::recurring_read_indexes::WORK_RUNS_CREATED_AT_INDEX_MIGRATION_ID;
        conn.execute_batch(&format!(
            "DROP INDEX work_runs_created_at_idx;
             {USAGE_WINDOW_INDEX_SQL};
             DELETE FROM schema_migrations WHERE id = '{migration_id}';"
        ))
        .unwrap();
    }
    drop(db);
    let upgraded = crate::WorkDb::open(path).unwrap();
    let conn = upgraded.connect().unwrap();
    let composite_present: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'work_runs_created_at_idx')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let legacy_present: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'work_runs_created_at_epoch_idx')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        composite_present,
        "opening an older database must add work_runs_created_at_idx"
    );
    assert!(
        !legacy_present,
        "upgrading must drop the superseded work_runs_created_at_epoch_idx"
    );
    drop(dir);
}

/// The seed fixture is the only way an isolated engine gets usage to show,
/// so it must keep applying to the current schema and keep covering every
/// case the usage rows request has to render.
#[test]
fn the_seed_fixture_applies_and_covers_every_driver_and_coverage_state() {
    use boss_protocol::{RunCoverage, UsageDimension};
    use boss_usage_report::{UsageRowsQuery, build_usage_rows_report, caveat};

    let (_dir, db) = open_db();
    db.connect()
        .unwrap()
        .execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL")))
        .expect("the seed fixture applies to a freshly migrated database");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let records = db.usage_records_for_window(0, now + 86_400).unwrap();
    assert_eq!(records.runs.len(), 33);

    let query = |since: i64| {
        UsageRowsQuery::builder()
            .since_epoch_s(since)
            .until_epoch_s(now + 86_400)
            .generated_at_epoch_s(now)
            .capture_start_epoch_s(1_785_144_180)
            .retention_max_age_secs(14 * 86_400)
            .build()
    };
    let priced = |model: &str, _tokens: boss_usage_report::PricedTokens| {
        (model.contains("claude") || model.contains("grok-4.6") || model.contains("gemini-4-neon")).then_some(1.0)
    };
    let report = build_usage_rows_report(&query(0), &records, Some(&priced));

    let experiment = report
        .observed_experiments
        .iter()
        .find(|e| e.experiment == "batched_search")
        .unwrap();
    let treatment = experiment.arms.iter().find(|a| a.arm == "treatment").unwrap();
    assert_eq!((treatment.runs, treatment.families), (4, 2));
    let stages = report
        .dimension_values
        .iter()
        .find(|d| d.dimension == UsageDimension::PipelineStage)
        .unwrap();
    for stage in [
        "filed_work",
        "review_finding_revision",
        "ci_fix_revision",
        "conflict_revision",
        "progression_minted_work",
        "post_merge_follow_up",
        "review_supervisor",
        "review_guide",
        "pre_merge_review",
        "post_merge_review",
        "project_design",
        "progression",
        "product_design",
        "automation_triage",
        "answer_agent",
        "unclassified",
    ] {
        assert!(stages.values.iter().any(|v| v.value == stage), "missing {stage}");
    }
    let series_records = db.usage_series_records_for_window(0, now + 86_400).unwrap();
    let supervisor = series_records
        .finished_executions
        .iter()
        .find(|e| e.execution_id == "exec_seed_a2")
        .unwrap();
    assert_eq!(supervisor.review_member_role.as_deref(), Some("supervisor"));
    assert_eq!(
        supervisor.experiment_arms.as_deref(),
        Some(r#"{"batched_search":"control"}"#)
    );

    let coverage = &report.coverage;
    assert_eq!(
        (
            coverage.runs_total,
            coverage.runs_complete,
            coverage.runs_partial,
            coverage.runs_zero,
            coverage.runs_unmeasured,
            coverage.runs_excluded_credit_billed
        ),
        (32, 25, 2, 1, 4, 1)
    );
    let end_reasons = report
        .dimension_values
        .iter()
        .find(|d| d.dimension == UsageDimension::EndReason)
        .unwrap();
    for expected in [
        "completed:delivered",
        "completed:no_changes_needed",
        "completed:undeclared",
        "failed:declared_blocked",
        "failed:pre_start",
        "orphaned:stale_worker_reconcile",
        "cancelled:parent_pr_merged",
        "abandoned:redundant_duplicate",
    ] {
        assert!(
            end_reasons.values.iter().any(|v| v.value == expected),
            "missing end_reason {expected} in {:?}",
            end_reasons.values
        );
    }
    assert_eq!(
        report.taskless.len(),
        6,
        "answer agent, automation triage, unresolvable progression, and 3 coordinator sessions"
    );
    // The review guide is listed under the task that owns its PR.
    let guide_owner = report
        .tasks
        .iter()
        .find(|t| t.task_id == "task_seed_a_claude")
        .expect("the guide's owning task is in the report");
    let guide = guide_owner
        .executions
        .iter()
        .find(|e| e.kind == "pr_review_guide")
        .expect("the review guide execution is listed under its owning task");
    assert_eq!(guide.work_item_id, "comparison_seed_1");
    assert_eq!(
        (guide.measurement.runs_measured, guide.measurement.input_tokens),
        (1, Some(10_000)),
        "the Codex guide run's 30,000 cached tokens are taken out of its input"
    );
    let coord = report
        .coordinator_measurement
        .as_ref()
        .expect("seed fixture must include coordinator usage");
    assert_eq!(coord.runs_total, 4);
    assert_eq!(coord.runs_measured, 3);
    assert_eq!(coord.runs_unmeasured, 1);
    let drivers = report
        .dimension_values
        .iter()
        .find(|d| d.dimension == UsageDimension::Driver)
        .unwrap();
    let driver_values: Vec<&str> = drivers.values.iter().map(|v| v.value.as_str()).collect();
    for expected in ["claude", "codex", "grok", "agy", "kiro", "(none)"] {
        assert!(
            driver_values.contains(&expected),
            "{expected} missing from {driver_values:?}"
        );
    }
    let kinds = report
        .dimension_values
        .iter()
        .find(|d| d.dimension == UsageDimension::ExecutionKind)
        .unwrap();
    assert!(
        kinds
            .values
            .iter()
            .any(|v| v.value == boss_protocol::COORDINATOR_USAGE_KIND && v.label == "Coordinator" && v.runs == 4),
        "execution_kind dimension must expose Coordinator: {:?}",
        kinds.values
    );
    let count = |code: &str| coverage.by_caveat.iter().find(|c| c.code == code).map_or(0, |c| c.runs);
    for code in [
        caveat::PRE_CAPTURE,
        caveat::DRIVER_NOT_RECORDED,
        caveat::SUBAGENTS_EXCLUDED,
        caveat::SYNTHETIC_MODEL,
        caveat::MODEL_FROM_LAUNCH_TUPLE,
        caveat::TOKENS_PARTIAL,
        caveat::USAGE_UNAVAILABLE,
        caveat::OVERLAPPING_EXECUTION,
    ] {
        assert!(count(code) > 0, "the seed has no run with caveat {code}");
    }
    assert_eq!(count(caveat::OVERLAPPING_EXECUTION), 2);
    assert!(report.spans_capture_boundary);
    assert!(report.overall.runs_unmeasured == 4 && report.overall.runs_zero == 1);
    assert_eq!(report.overall.runs_excluded_credit_billed, 1);
    assert_eq!(report.overall.runs_total, 33);
    assert_eq!(report.overall.provider_credits.len(), 1);
    assert_eq!(report.overall.provider_credits[0].unit, "kiro_credit");

    // Grok and Antigravity: cache writes stay NULL in stored tokens and
    // still price as an API-equivalent subscription estimate.
    let all_runs: Vec<_> = report
        .tasks
        .iter()
        .flat_map(|t| std::iter::once(t).chain(t.revisions.iter()))
        .flat_map(|t| t.executions.iter())
        .flat_map(|e| e.runs.iter().map(move |r| (e.driver.as_deref(), r)))
        .collect();
    for driver in ["grok", "agy"] {
        let (_, run) = all_runs
            .iter()
            .find(|(d, r)| *d == Some(driver) && r.coverage == RunCoverage::Partial)
            .unwrap_or_else(|| panic!("a partial {driver} run"));
        assert_eq!(run.tokens.as_ref().unwrap().cache_creation, None);
        assert_eq!(run.agent_active_ms, None);
        assert_eq!(run.unpriceable_cause, None);
        assert_eq!(run.estimated_usd, Some(1.0));
        assert!(
            run.caveats
                .iter()
                .any(|c| c.detail.as_deref() == Some("API-equivalent estimate (subscription driver)")),
            "{driver} missing subscription_estimate"
        );
    }

    // The context shape: Claude and Codex record all four figures, Grok
    // and Antigravity only the first and peak prompt, and the runs that
    // made no model call or were never captured record none.
    let calls = &report.overall_calls;
    assert_eq!((calls.runs_with_rounds, calls.rounds), (28, 447));
    // Coordinator hourly/model slices contribute their recorded rounds,
    // but do not invent worker-run first-call or compaction observations.
    let coordinator_rounds: i64 = report
        .taskless
        .iter()
        .filter(|execution| execution.kind == "coordinator")
        .map(|execution| execution.calls.rounds)
        .sum();
    assert_eq!(coordinator_rounds, 99);
    assert_eq!(calls.rounds - coordinator_rounds, 348);
    assert_eq!(calls.runs_with_first_call_context, 23);
    assert_eq!(calls.runs_with_peak_context, 23);
    assert_eq!(calls.max_peak_context, Some(205_000));
    assert_eq!(
        (calls.runs_with_compactions_recorded, calls.runs_compacted),
        (21, 4),
        "Grok and Antigravity record no compactions; they are not 21 + 2 runs that did not compact"
    );

    // End-reason dimension: the seed covers completed, failed, orphaned,
    // cancelled, and abandoned end reasons from done declarations, engine
    // error text, and abandonment audit rows.
    let mut by_end_reason = query(0);
    by_end_reason.group_by = vec![boss_protocol::UsageDimension::EndReason];
    let end_reason_report = build_usage_rows_report(&by_end_reason, &records, None);
    let end_reason_keys: std::collections::BTreeSet<&str> = end_reason_report
        .groups
        .iter()
        .map(|g| g.key[0].value.as_str())
        .collect();
    for expected in [
        boss_usage_report::end_reason_code::COMPLETED_DELIVERED,
        boss_usage_report::end_reason_code::COMPLETED_NO_CHANGES_NEEDED,
        boss_usage_report::end_reason_code::FAILED_DECLARED_BLOCKED,
        boss_usage_report::end_reason_code::FAILED_PRE_START,
        boss_usage_report::end_reason_code::ORPHANED_STALE_WORKER_RECONCILE,
        boss_usage_report::end_reason_code::CANCELLED_PARENT_PR_MERGED,
        boss_usage_report::end_reason_code::ABANDONED_REDUNDANT_DUPLICATE,
    ] {
        assert!(
            end_reason_keys.contains(expected),
            "the seed is missing end_reason group {expected} (found {end_reason_keys:?})"
        );
    }
    for driver in ["grok", "agy"] {
        let (_, run) = all_runs
            .iter()
            .find(|(d, _)| *d == Some(driver))
            .unwrap_or_else(|| panic!("a {driver} run"));
        assert!(run.first_call_context_tokens.is_some() && run.peak_context_tokens.is_some());
        assert_eq!((run.first_call_cache_write_tokens, run.compactions), (None, None));
        assert_eq!(
            run.tool_calls, None,
            "{driver} runs must keep tool_calls NULL in the seed fixture"
        );
    }

    // Tool-call classes: 17 Claude and Codex worker runs record them;
    // Grok, Antigravity, pre-capture, zero, synthetic, unmeasured, and
    // coordinator rows stay NULL.
    let tools = &report.overall_tool_calls;
    assert_eq!(tools.runs_with_tool_calls, 17);
    assert!(tools.shell_classes_approximate);
    assert_eq!(tools.poll.calls, 11);
    assert_eq!(tools.wait.calls, 4);
    assert_eq!(tools.ci_watch.calls, 2);
    assert_eq!(
        (tools.runs_with_poll_yield, tools.poll_requested_yield_ms),
        (3, 330_000)
    );
    assert_eq!((tools.runs_with_poll_wall_gap, tools.poll_wall_gap_ms), (3, 130_900));
    for coord_exec in report
        .taskless
        .iter()
        .filter(|execution| execution.kind == boss_protocol::COORDINATOR_USAGE_KIND)
    {
        assert_eq!(coord_exec.tool_calls.runs_with_tool_calls, 0);
    }

    // A recent window: the chain root whose own run is 40 days old is
    // still emitted to hold its recent revision.
    let recent = build_usage_rows_report(&query(now - 7 * 86_400), &records, None);
    let ghost = recent
        .tasks
        .iter()
        .find(|t| t.task_id == "task_seed_c_ghost_root")
        .unwrap();
    assert_eq!(ghost.direct.runs_total, 0);
    assert_eq!(ghost.runs_outside_window, 1);
    assert_eq!(ghost.revisions.len(), 1);
    assert!(ghost.inclusive.as_ref().unwrap().total_tokens > 0);
}

#[test]
fn usage_series_records_include_chain_member_runs_after_until_for_members_created_in_window() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let chore = create_test_chore(&db, &product_id, "created in window");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let in_window = create_run(&db, &execution.id, "completed");
    let late = create_run(&db, &execution.id, "completed");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET created_at = '1500', completed_at = '1800' WHERE id = ?1",
            params![chore.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET created_at = '1500', finished_at = '1800' WHERE id = ?1",
            params![execution.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_runs SET created_at = '1600' WHERE id = ?1",
            params![in_window],
        )
        .unwrap();
        conn.execute("UPDATE work_runs SET created_at = '3000' WHERE id = ?1", params![late])
            .unwrap();
    }
    let records = db.usage_series_records_for_window(1_000, 2_000).unwrap();
    assert!(records.runs.iter().any(|r| r.run_id == in_window));
    assert_eq!(
        records.runs.iter().filter(|r| r.run_id == late).count(),
        1,
        "a run after `until` of a chain member created inside the window is counted once"
    );
}

#[test]
fn usage_series_completion_cost_includes_member_run_after_until_independent_of_since() {
    use boss_protocol::UsageBucketWidth;
    use boss_usage_report::{UsageSeriesQuery, build_usage_series_report};

    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "root", &product_id, "chore", None);
    conn.execute(
        "UPDATE tasks SET created_at = '1500', completed_at = '1800' WHERE id = 'root'",
        [],
    )
    .unwrap();
    // In-window execution (finished inside the window): 5 in / 7 out.
    insert_run(&conn, "r_in", "e_in", "root", "chore_implementation", 1_600);
    conn.execute("UPDATE work_executions SET finished_at = '1800' WHERE id = 'e_in'", [])
        .unwrap();
    // Post-merge execution created after `until` and still unfinished, so it
    // cannot enter the finished-executions fetch: only the chain-member
    // fetch can supply it. 5 in / 7 out.
    insert_run(&conn, "r_late", "e_late", "root", "chore_implementation", 3_100);
    drop(conn);

    let build = |since: i64| {
        let records = db.usage_series_records_for_window(since, 2_000).unwrap();
        let q = UsageSeriesQuery::builder()
            .since_epoch_s(since)
            .until_epoch_s(2_000)
            .generated_at_epoch_s(10_000)
            .capture_start_epoch_s(0)
            .completed_at_start_epoch_s(0)
            .retention_max_age_secs(14 * 86_400)
            .bucket(UsageBucketWidth::Week)
            .build();
        let report = build_usage_series_report(&q, &records, None);
        let sum = |f: &dyn Fn(&boss_protocol::CostMeasurement) -> Option<i64>| -> (i64, i64) {
            let cells = report.buckets.iter().flat_map(|b| b.cells.iter());
            let own: i64 = cells.clone().filter_map(|c| f(&c.measurement)).sum();
            let completed: i64 = cells.filter_map(|c| f(&c.tasks_completed_cost)).sum();
            (own, completed)
        };
        (sum(&|m| m.input_tokens), sum(&|m| m.output_tokens))
    };
    // The window's own measurement excludes the post-`until` run; the
    // completed root's attributed cost includes it exactly once.
    assert_eq!(build(1_000), ((5, 10), (7, 14)));
    // Widening `since` must not change the completion bucket's cost.
    assert_eq!(build(0), ((5, 10), (7, 14)));
}

#[test]
fn usage_series_records_pull_out_of_window_chain_runs_for_tasks_completed_in_window() {
    use boss_protocol::UsageBucketWidth;
    use boss_usage_report::{UsageSeriesQuery, build_usage_series_report, note};

    let (_dir, db) = open_db();
    db.connect()
        .unwrap()
        .execute_batch(include_str!(env!("BOSS_USAGE_SEED_SQL")))
        .expect("the seed fixture applies to a freshly migrated database");
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    // 7-day window: task_seed_c_ghost_root completed 10h ago, while its own
    // run (`run_seed_c0_1`) was 40 days ago (outside the 7d window!).
    let since = now - 7 * 86_400;
    let until = now + 86_400;
    let records = db.usage_series_records_for_window(since, until).unwrap();
    assert!(
        records.runs.iter().any(|r| r.run_id == "run_seed_c0_1"),
        "out-of-window root run must be pulled for attributed task cost"
    );
    let q = UsageSeriesQuery::builder()
        .since_epoch_s(since)
        .until_epoch_s(until)
        .generated_at_epoch_s(now)
        .capture_start_epoch_s(1_785_144_180)
        .completed_at_start_epoch_s(1_782_805_232)
        .retention_max_age_secs(14 * 86_400)
        .bucket(UsageBucketWidth::Week)
        .build();
    let report = build_usage_series_report(&q, &records, None);
    assert!(!report.buckets.is_empty());
    // Grok + Antigravity both lack agent_active_ms in the seed fixture -> 2 excluded.
    assert_eq!(report.coverage.runs_excluded_from_active_hour, 2);
    assert!(
        report
            .coverage
            .notes
            .iter()
            .any(|n| n.code == note::ACTIVE_TIME_MISSING)
    );
    let total_completed_task_runs: u32 = report
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.tasks_completed_cost.runs_total)
        .sum();
    let total_window_runs: u32 = report
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.measurement.runs_total)
        .sum();
    // Window has 30 runs (26 worker runs minus pre-capture h1 and 40d-old
    // c0, plus 4 coordinator slices in the last 48h).
    // Completed tasks in 7d include ghost_root (which pulls in c0!).
    assert_eq!(total_window_runs, 30);
    assert!(
        total_completed_task_runs > 0,
        "completed tasks in 7d must carry attributed chain runs"
    );
    // Specifically verify ghost_root's out-of-window run (750,800 tokens) is
    // included in tasks_completed_cost across the 7d window.
    let completed_tasks_total: u32 = report
        .buckets
        .iter()
        .flat_map(|b| b.cells.iter())
        .map(|c| c.tasks_completed)
        .sum();
    // 14 seed tasks total: 3 are revisions (b_rev1, b_rev2, c_ghost_rev),
    // 1 completed pre-capture (h_precapture) => 10 completed chain-root tasks in 7d.
    assert_eq!(completed_tasks_total, 10);
}

#[test]
fn usage_series_loads_pre_window_runs_of_in_window_finished_executions() {
    use boss_protocol::{UsageBucketWidth, UsageDimension, UsageFilter};
    use boss_usage_report::{UsageSeriesQuery, build_usage_series_report};

    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "t_open", &product_id, "chore", None);
    conn.execute(
        "UPDATE tasks SET status = 'active', completed_at = NULL WHERE id = 't_open'",
        [],
    )
    .unwrap();
    insert_run_with_driver(
        &conn,
        "r_early",
        "e_late",
        "t_open",
        "chore_implementation",
        1_000,
        Some("claude"),
    );
    conn.execute(
        "UPDATE work_executions SET finished_at = '5000', model = 'opus' WHERE id = 'e_late'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_runs SET model = 'claude-sonnet-4', input_tokens = 40, output_tokens = 10,
             cache_creation_tokens = 0, cache_read_tokens = 0 WHERE id = 'r_early'",
        [],
    )
    .unwrap();
    insert_run_with_driver(
        &conn,
        "r_in_window",
        "e_in_window",
        "t_open",
        "chore_implementation",
        4_500,
        Some("claude"),
    );
    conn.execute(
        "UPDATE work_executions SET finished_at = '5000' WHERE id = 'e_in_window'",
        [],
    )
    .unwrap();
    drop(conn);

    let records = db.usage_series_records_for_window(4_000, 6_000).unwrap();
    assert!(
        records
            .runs
            .iter()
            .any(|r| r.run_id == "r_early" && r.run_model.as_deref() == Some("claude-sonnet-4")),
        "the execution's only run predates `since` and must still be loaded for grouping"
    );
    let in_window_count = records.runs.iter().filter(|r| r.run_id == "r_in_window").count();
    assert_eq!(
        in_window_count, 1,
        "an execution created in-window must not be re-fetched as a pre-window extra"
    );
    assert_eq!(records.finished_executions.len(), 2);

    let q = UsageSeriesQuery::builder()
        .since_epoch_s(4_000)
        .until_epoch_s(6_000)
        .generated_at_epoch_s(6_000)
        .capture_start_epoch_s(0)
        .completed_at_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .bucket(UsageBucketWidth::Hour)
        .group_by(UsageDimension::Model)
        .filters(vec![
            UsageFilter {
                dimension: UsageDimension::Model,
                values: vec!["claude-sonnet-4".into()],
            },
            UsageFilter {
                dimension: UsageDimension::Coverage,
                values: vec!["measured".into()],
            },
        ])
        .build();
    let report = build_usage_series_report(&q, &records, None);
    assert_eq!(report.groups, vec!["claude-sonnet-4"]);
    assert_eq!(report.buckets[0].cells[0].executions_completed, 1);
    assert_eq!(
        report.buckets[0].cells[0].measurement.runs_total, 0,
        "the pre-window run is attribution-only"
    );
}

#[test]
fn allocated_only_cost_drivers_are_resolved_not_launch_tuples() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let conn = db.connect().unwrap();
    insert_task(&conn, "allocated", &product, "chore", None);
    for (id, model) in [("null_model", None), ("empty_model", Some(""))] {
        insert_run_with_driver(&conn, id, id, "allocated", "chore_implementation", 1500, Some("kiro"));
        conn.execute("UPDATE work_executions SET model=?2 WHERE id=?1", params![id, model])
            .unwrap();
    }
    drop(conn);
    let records = db.usage_records_for_window(1000, 2000).unwrap();
    assert_eq!(records.runs.len(), 2);
    for run in &records.runs {
        assert_eq!(run.driver, RecordedDriver::Resolved("kiro".into()));
    }
    for execution in &records.duration_executions {
        assert_eq!(execution.driver, RecordedDriver::Resolved("kiro".into()));
    }
    let costs = db.cost_records_for_window(1000, 2000).unwrap();
    assert_eq!(costs.len(), 2);
    assert!(costs.iter().all(|cost| cost.driver.as_deref() == Some("kiro")));
}

#[test]
fn cost_and_usage_reads_project_persisted_launch_effort_value_and_source() {
    let (_dir, db) = open_db();
    let product = create_product(&db);

    let high_chore = create_test_chore(&db, &product, "high effort");
    let high = create_ready_chore_execution(&db, &high_chore.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&high.id)
            .driver("claude")
            .model("sonnet")
            .effort_level(EffortLevel::Medium)
            .effort_value("high")
            .effort_source("effort_level")
            .build(),
    )
    .unwrap();
    let high_run = create_run(&db, &high.id, "completed");
    set_tokens(&db, &high_run, 100, 10);

    let knobless_chore = create_test_chore(&db, &product, "no effort knob");
    let knobless = create_ready_chore_execution(&db, &knobless_chore.id);
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&knobless.id)
            .driver("kiro")
            .model("amazon-ergo")
            .effort_level(EffortLevel::Large)
            .effort_source(boss_protocol::EFFORT_SOURCE_NO_EFFORT_KNOB)
            .build(),
    )
    .unwrap();
    let knobless_run = create_run(&db, &knobless.id, "completed");
    set_tokens(&db, &knobless_run, 50, 5);

    let cost_records = db.cost_records_for_window(0, i64::MAX).unwrap();
    let high_cost = cost_records.iter().find(|r| r.run_id == high_run).unwrap();
    assert_eq!(high_cost.effort_value.as_deref(), Some("high"));
    assert_eq!(high_cost.effort_source.as_deref(), Some("effort_level"));
    let knobless_cost = cost_records.iter().find(|r| r.run_id == knobless_run).unwrap();
    assert_eq!(knobless_cost.effort_value, None);
    assert_eq!(
        knobless_cost.effort_source.as_deref(),
        Some(boss_protocol::EFFORT_SOURCE_NO_EFFORT_KNOB)
    );

    let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
    let high_usage = usage.runs.iter().find(|r| r.run_id == high_run).unwrap();
    assert_eq!(high_usage.execution_effort_value.as_deref(), Some("high"));
    assert_eq!(high_usage.execution_effort_source.as_deref(), Some("effort_level"));
    let knobless_usage = usage.runs.iter().find(|r| r.run_id == knobless_run).unwrap();
    assert_eq!(knobless_usage.execution_effort_value, None);
    assert_eq!(
        knobless_usage.execution_effort_source.as_deref(),
        Some(boss_protocol::EFFORT_SOURCE_NO_EFFORT_KNOB)
    );
    let knobless_exec = usage
        .duration_executions
        .iter()
        .find(|e| e.execution_id == knobless.id)
        .unwrap();
    assert_eq!(knobless_exec.execution_effort_value, None);
    assert_eq!(
        knobless_exec.execution_effort_source.as_deref(),
        Some(boss_protocol::EFFORT_SOURCE_NO_EFFORT_KNOB)
    );
}
