//! Run-history query and query-plan tests for [`WorkDb::run_records`].

use super::tests::{create_run, set_tokens};
use super::*;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};

#[test]
fn run_records_resolves_missing_drivers_before_filtering_and_limiting() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let task = create_test_chore(&db, &product_id, "Fallback attribution");
    let fallback = create_ready_chore_execution(&db, &task.id);
    let other_task = create_test_chore(&db, &product_id, "Other fallback attribution");
    let other = create_ready_chore_execution(&db, &other_task.id);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'codex' WHERE id = ?1", [&task.id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'claude' WHERE id = ?1", [&other_task.id])
        .unwrap();
    let fallback_run = create_run(&db, &fallback.id, "failed");
    let other_run = create_run(&db, &other.id, "failed");
    let conn = db.connect().unwrap();
    conn.execute("UPDATE work_runs SET created_at = '100' WHERE id = ?1", [&fallback_run])
        .unwrap();
    conn.execute("UPDATE work_runs SET created_at = '200' WHERE id = ?1", [&other_run])
        .unwrap();
    conn.execute(
        "UPDATE work_executions SET driver = NULL WHERE id IN (?1, ?2)",
        params![&fallback.id, &other.id],
    )
    .unwrap();
    let launch_driver: Option<String> = conn
        .query_row(
            "SELECT driver FROM work_executions WHERE id = ?1",
            [&fallback.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(launch_driver, None);
    drop(conn);

    let all = db.run_records(&RunQueryFilter::default()).unwrap();
    assert_eq!(
        all.iter().find(|r| r.run_id == fallback_run).unwrap().driver.as_deref(),
        Some("codex")
    );
    for limit in [None, Some(1), Some(0)] {
        let rows = db
            .run_records(&RunQueryFilter {
                driver: Some("codex"),
                limit,
                newest_first: true,
                ..Default::default()
            })
            .unwrap();
        if limit == Some(0) {
            assert!(rows.is_empty());
        } else {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].run_id, fallback_run);
            assert_eq!(rows[0].driver.as_deref(), Some("codex"));
        }
    }
}

#[test]
fn run_records_filters_by_driver_kind_status_and_orders_newest_first() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let task = create_test_chore(&db, &product_id, "Investigate driver failures");
    let exec_claude = create_ready_chore_execution(&db, &task.id);
    let exec_agy = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&exec_claude.id, "claude", "claude-sonnet-5", None)
        .unwrap();
    db.record_execution_launch_config(&exec_agy.id, "agy", "gemini-4-hydrogen-medium", None)
        .unwrap();

    let run_1 = create_run(&db, &exec_claude.id, "failed");
    let run_2 = create_run(&db, &exec_agy.id, "failed");
    let run_3 = create_run(&db, &exec_agy.id, "completed");
    set_tokens(&db, &run_3, 42, 8);
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "UPDATE work_runs SET created_at = '100', started_at = '101', finished_at = '105' WHERE id = '{run_1}';
             UPDATE work_runs SET created_at = '200', started_at = '201', finished_at = '202' WHERE id = '{run_2}';
             UPDATE work_runs SET created_at = '300', started_at = '301', finished_at = '310' WHERE id = '{run_3}';"
        ))
        .unwrap();

    let agy_failed = db
        .run_records(&RunQueryFilter {
            since_epoch_s: Some(100),
            until_epoch_s: Some(400),
            driver: Some("agy"),
            kind: Some("chore_implementation"),
            status: Some("failed"),
            newest_first: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(agy_failed.len(), 1);
    assert_eq!(agy_failed[0].run_id, run_2);
    assert_eq!(agy_failed[0].driver.as_deref(), Some("agy"));
    assert_eq!(agy_failed[0].started_at_epoch_s, Some(201));
    assert_eq!(agy_failed[0].finished_at_epoch_s, Some(202));
    assert_eq!(agy_failed[0].input_tokens, None);

    let newest = db
        .run_records(&RunQueryFilter {
            since_epoch_s: Some(100),
            until_epoch_s: Some(400),
            limit: Some(2),
            newest_first: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        newest.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
        vec![run_3.as_str(), run_2.as_str()]
    );
}

#[test]
fn window_query_uses_work_runs_created_at_index_and_stays_fast_for_6000_runs() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let task = create_test_chore(&db, &product_id, "Synthetic load test");
    let exec = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&exec.id, "codex", "gpt-5-codex", None)
        .unwrap();

    let conn = db.connect().unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    {
        let mut stmt = conn
            .prepare(
                "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, started_at, finished_at)
                 VALUES (?1, ?2, 'worker-1', 'completed', ?3, ?3, ?4)",
            )
            .unwrap();
        let base_ts: i64 = 1_790_000_000;
        // Seed 12,000 runs across 28 days (~6,000 in the recent 14-day window).
        for i in 0..12_000i64 {
            let ts = base_ts + i * 200;
            let id = format!("run_perf_{i:05}");
            stmt.execute(params![id, exec.id, ts.to_string(), (ts + 15).to_string()])
                .unwrap();
        }
    }
    conn.execute_batch("COMMIT; ANALYZE;").unwrap();

    let window_end = 1_790_000_000 + 12_000 * 200;
    let window_start = window_end - 14 * 86_400;

    let (sql, values) = compose_run_records_sql(&RunQueryFilter {
        since_epoch_s: Some(window_start),
        until_epoch_s: Some(window_end),
        newest_first: true,
        ..Default::default()
    });
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(rusqlite::params_from_iter(values.iter()), |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let plan_text = plan.join(" | ");
    assert!(
        plan_text.contains("work_runs_created_at_idx"),
        "expected window query to use work_runs_created_at_idx, got: {plan_text}"
    );
    assert!(
        !plan_text.contains("USE TEMP B-TREE FOR ORDER BY"),
        "expected index order to avoid temp B-tree sort, got: {plan_text}"
    );
    drop(conn);

    let t0 = std::time::Instant::now();
    let rows = db
        .run_records(&RunQueryFilter {
            since_epoch_s: Some(window_start),
            until_epoch_s: Some(window_end),
            newest_first: true,
            ..Default::default()
        })
        .unwrap();
    let elapsed = t0.elapsed();
    eprintln!(
        "work_runs 14-day window query: {} rows in {:.2}ms (plan: {plan_text})",
        rows.len(),
        elapsed.as_secs_f64() * 1000.0
    );
    assert!(rows.len() >= 6_000);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "14-day window query took too long: {elapsed:?}"
    );
}

#[test]
fn work_item_only_query_does_not_scan_work_runs() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let noise_task = create_test_chore(&db, &product_id, "Noise task");
    let noise_exec = create_ready_chore_execution(&db, &noise_task.id);
    let target_task = create_test_chore(&db, &product_id, "Target task");
    let target_exec = create_ready_chore_execution(&db, &target_task.id);

    let conn = db.connect().unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    {
        let mut stmt = conn
            .prepare(
                "INSERT INTO work_runs (id, execution_id, agent_id, status, created_at)
                 VALUES (?1, ?2, 'worker-1', 'completed', ?3)",
            )
            .unwrap();
        let base_ts: i64 = 1_790_000_000;
        for i in 0..2_000i64 {
            stmt.execute(params![
                format!("run_noise_{i:04}"),
                noise_exec.id,
                (base_ts + i).to_string()
            ])
            .unwrap();
        }
        for i in 0..3i64 {
            stmt.execute(params![
                format!("run_target_{i}"),
                target_exec.id,
                (base_ts + 10_000 + i).to_string()
            ])
            .unwrap();
        }
    }
    conn.execute_batch("COMMIT; ANALYZE;").unwrap();

    for limit in [None, Some(20)] {
        let (sql, values) = compose_run_records_sql(&RunQueryFilter {
            work_item_id: Some(&target_task.id),
            limit,
            newest_first: true,
            ..Default::default()
        });
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(rusqlite::params_from_iter(values.iter()), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let plan_text = plan.join(" | ");
        assert!(
            !plan_text.contains("SCAN wr") && !plan_text.contains("SCAN work_runs"),
            "unwindowed work-item query (limit={limit:?}) must not scan work_runs, got: {plan_text}"
        );
    }
}

#[test]
fn run_records_includes_unmeasured_runs_without_a_tasks_row() {
    let (_dir, db) = open_db();
    let product_id = create_product(&db);
    let task = create_test_chore(&db, &product_id, "Ordinary task run");
    let task_exec = create_ready_chore_execution(&db, &task.id);
    let task_run = create_run(&db, &task_exec.id, "completed");
    set_tokens(&db, &task_run, 10, 2);

    let comment_id = "comment_owner_1";
    let auto_id = "auto_owner_1";
    let comparison_id = "cmp_owner_1";
    let answer_exec = db
        .create_answer_agent_execution(comment_id, "https://example.test/repo.git")
        .unwrap();
    let triage_exec = db
        .create_automation_triage_execution(auto_id, "https://example.test/repo.git")
        .unwrap();
    let guide_exec = db
        .create_pr_review_guide_execution(comparison_id, "https://example.test/repo.git")
        .unwrap();
    let answer_run = create_run(&db, &answer_exec.id, "failed");
    let triage_run = create_run(&db, &triage_exec.id, "failed");
    let guide_run = create_run(&db, &guide_exec.id, "orphaned");
    db.connect()
        .unwrap()
        .execute_batch(&format!(
            "UPDATE work_runs SET created_at = '100' WHERE id = '{task_run}';
             UPDATE work_runs SET created_at = '200' WHERE id = '{answer_run}';
             UPDATE work_runs SET created_at = '300' WHERE id = '{triage_run}';
             UPDATE work_runs SET created_at = '400' WHERE id = '{guide_run}';"
        ))
        .unwrap();

    let listed = db
        .run_records(&RunQueryFilter {
            since_epoch_s: Some(50),
            until_epoch_s: Some(500),
            newest_first: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        listed.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
        vec![
            guide_run.as_str(),
            triage_run.as_str(),
            answer_run.as_str(),
            task_run.as_str()
        ]
    );

    let answer = listed.iter().find(|r| r.run_id == answer_run).unwrap();
    assert_eq!(answer.execution_kind, "answer_agent");
    assert_eq!(answer.work_item_id, comment_id);
    assert_eq!(answer.work_item_name, None);
    assert_eq!(answer.work_item_short_id, None);
    assert_eq!(answer.input_tokens, None);
    assert_eq!(answer.run_status, "failed");

    let triage = listed.iter().find(|r| r.run_id == triage_run).unwrap();
    assert_eq!(triage.execution_kind, "automation_triage");
    assert_eq!(triage.work_item_id, auto_id);
    assert_eq!(triage.work_item_name, None);
    assert_eq!(triage.work_item_short_id, None);

    let guide = listed.iter().find(|r| r.run_id == guide_run).unwrap();
    assert_eq!(guide.execution_kind, "pr_review_guide");
    assert_eq!(guide.work_item_id, comparison_id);
    assert_eq!(guide.work_item_name, None);
    assert_eq!(guide.work_item_short_id, None);

    let task_row = listed.iter().find(|r| r.run_id == task_run).unwrap();
    assert_eq!(task_row.work_item_name.as_deref(), Some("Ordinary task run"));
    assert_eq!(task_row.work_item_short_id, task.short_id);

    let by_comment = db
        .run_records(&RunQueryFilter {
            work_item_id: Some(comment_id),
            newest_first: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_comment.len(), 1);
    assert_eq!(by_comment[0].run_id, answer_run);

    // The cost window also counts runs with no task, oldest first.
    let cost_window = db.cost_records_for_window(50, 500).unwrap();
    assert_eq!(
        cost_window.iter().map(|r| r.run_id.as_str()).collect::<Vec<_>>(),
        vec![
            task_run.as_str(),
            answer_run.as_str(),
            triage_run.as_str(),
            guide_run.as_str()
        ]
    );
}

#[test]
fn cost_row_mapping_preserves_every_owned_field_and_null() {
    let conn = Connection::open_in_memory().unwrap();
    let record: boss_engine_storage_values::CostRunRecord = conn
        .query_row(
            "SELECT 'run-a', 'exec-a', 'task-a', 'Work name', 'task_implementation',
                    'completed', 'orphaned', 100, 42, 'model-a', 'high', 'medium',
                    0, 11, 12, 5, 7, 13, 14, 99, 'grok', NULL, 2, 80, 60, 1, 'launch-model', 120,
                    'high', 'effort_level'",
            [],
            map_cost_run_record,
        )
        .unwrap();
    let builder: boss_engine_storage_values::CostRunRecordBuilder =
        boss_engine_storage_values::CostRunRecord::builder();
    let expected = builder
        .run_id("run-a")
        .execution_id("exec-a")
        .work_item_id("task-a")
        .work_item_name("Work name")
        .execution_kind("task_implementation")
        .execution_status("completed")
        .run_status("orphaned")
        .created_at_epoch_s(100)
        .work_item_short_id(42)
        .model("model-a")
        .reasoning("high")
        .effort_level("medium")
        .input_tokens(0)
        .output_tokens(11)
        .cache_creation_tokens(12)
        .cache_creation_5m_tokens(5)
        .cache_creation_1h_tokens(7)
        .cache_read_tokens(13)
        .agent_active_ms(14)
        .started_at_epoch_s(99)
        .driver("grok")
        .rounds(2)
        .peak_context_tokens(80)
        .first_call_context_tokens(60)
        .compactions(1)
        .execution_model("launch-model")
        .finished_at_epoch_s(120)
        .effort_value("high")
        .effort_source("effort_level")
        .build();
    assert_eq!(record, expected);

    let absent = conn
        .query_row(
            "SELECT 'run-a', 'exec-a', 'task-a', NULL, 'task_implementation',
                    'completed', 'orphaned', 100, NULL, NULL, NULL, NULL,
                    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
                    NULL, NULL",
            [],
            map_cost_run_record,
        )
        .unwrap();
    assert_eq!(
        absent,
        CostRunRecord::builder()
            .run_id("run-a")
            .execution_id("exec-a")
            .work_item_id("task-a")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("orphaned")
            .created_at_epoch_s(100)
            .build(),
        "a run with no task keeps a NULL name"
    );
}
