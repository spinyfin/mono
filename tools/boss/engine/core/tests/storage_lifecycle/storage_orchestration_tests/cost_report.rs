use super::raw;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use crate::work::WorkDb;
use boss_engine_effort::sol::{ASTRA_MODEL, SOL_MODEL};
use boss_protocol::WorkExecution;
use rusqlite::params;

fn measured_run(db: &WorkDb, execution: &WorkExecution, model: &str, tokens: i64, time: i64) {
    db.record_execution_launch_config(&execution.id, "codex", model, None)
        .unwrap();
    let run = db
        .create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
    let conn = raw(db);
    conn.execute(
        "UPDATE work_executions SET created_at=?2,started_at=?2,status='completed' WHERE id=?1",
        params![execution.id, time.to_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_runs SET model=?2,input_tokens=?3,output_tokens=0,created_at=?4 WHERE id=?1",
        params![run.id, model, tokens, time.to_string()],
    )
    .unwrap();
}

#[test]
fn report_joins_revisions_retries_and_findings_once_and_observes_only_first_ci() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "root");
    let first = create_ready_chore_execution(&db, &task.id);
    db.set_codex_sol_percentage(100).unwrap();
    raw(&db)
        .execute("UPDATE tasks SET pr_head_sha='stale' WHERE id=?1", [&task.id])
        .unwrap();
    assert_eq!(
        db.select_codex_sol_model(&first.id, true, ASTRA_MODEL).unwrap(),
        SOL_MODEL
    );
    measured_run(&db, &first, SOL_MODEL, 100, 10);
    let historical = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&historical.id, "codex", ASTRA_MODEL, None)
        .unwrap();
    let conn = raw(&db);
    conn.execute(
        "UPDATE work_executions SET created_at='5',started_at='5',status='completed' WHERE id=?1",
        [&historical.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url='https://github.com/org/repo/pull/1',status='in_review' WHERE id=?1",
        [&task.id],
    )
    .unwrap();
    drop(conn);
    // A stale poll from before enrollment must not enter the experiment.
    db.update_task_pr_poll_state(
        &task.id,
        crate::work::PrPollStateInput {
            pr_head_sha: Some("stale"),
            ci_required_state: "success",
            ..Default::default()
        },
    )
    .unwrap();
    db.update_task_pr_poll_state(
        &task.id,
        crate::work::PrPollStateInput {
            pr_head_sha: Some("first"),
            ci_required_state: "in_progress",
            ..Default::default()
        },
    )
    .unwrap();
    db.update_task_pr_poll_state(
        &task.id,
        crate::work::PrPollStateInput {
            pr_head_sha: Some("first"),
            ci_required_state: "fail",
            ..Default::default()
        },
    )
    .unwrap();
    db.update_task_pr_poll_state(
        &task.id,
        crate::work::PrPollStateInput {
            pr_head_sha: Some("first"),
            ci_required_state: "success",
            ..Default::default()
        },
    )
    .unwrap();
    let conn = raw(&db);
    conn.execute("UPDATE work_executions SET status='failed' WHERE id=?1", [&first.id])
        .unwrap();
    drop(conn);
    let retry = create_ready_chore_execution(&db, &task.id);
    assert_eq!(
        db.select_codex_sol_model(&retry.id, true, ASTRA_MODEL).unwrap(),
        ASTRA_MODEL
    );
    measured_run(&db, &retry, ASTRA_MODEL, 200, 20);
    // Queue creation order and random execution IDs must not move a
    // PR to the retry's arm when both launches have the same second.
    raw(&db)
        .execute(
            "UPDATE work_executions SET created_at='1',started_at='10' WHERE id=?1",
            [&retry.id],
        )
        .unwrap();
    let revision = create_test_chore(&db, &product, "revision");
    raw(&db)
        .execute(
            "UPDATE tasks SET kind='revision',parent_task_id=?2 WHERE id=?1",
            params![revision.id, task.id],
        )
        .unwrap();
    let revision_execution = create_ready_chore_execution(&db, &revision.id);
    db.select_codex_sol_model(&revision_execution.id, true, ASTRA_MODEL)
        .unwrap();
    measured_run(&db, &revision_execution, SOL_MODEL, 300, 30);
    for (id, findings, outcome) in [
        ("verdict", 3, crate::work::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS),
        ("duplicate", 5, crate::work::REVIEW_GATE_OUTCOME_DROPPED_DUPLICATE_HEAD),
        ("stale", 4, crate::work::REVIEW_GATE_OUTCOME_STALE_HEAD),
    ] {
        raw(&db)
            .execute(
                "INSERT INTO pr_review_verdicts(id,execution_id,work_item_id,findings_count,gate_outcome,created_at)
                VALUES (?1,?2,?3,?4,?5,'25')",
                params![id, retry.id, task.id, findings, outcome],
            )
            .unwrap();
    }
    db.mark_chore_pr_merged(&task.id, "https://github.com/org/repo/pull/1")
        .unwrap();
    raw(&db)
        .execute(
            "UPDATE sol_pr_outcomes SET merged_at='40' WHERE work_item_id=?1",
            [&task.id],
        )
        .unwrap();
    let records = db.sol_comparison_records().unwrap();
    assert_eq!(records.len(), 1);
    let report = crate::cost_report::sol::build_sol_report(&records);
    let sol = &report.arms[0];
    assert_eq!(sol.prs, 1);
    assert_eq!(sol.first_attempt_ci_passes, 0);
    assert_eq!(sol.ci_observed_prs, 1);
    assert_eq!(sol.revisions_before_merge, 1);
    assert_eq!(sol.review_findings, 3);
    assert_eq!(sol.tokens_per_merged_pr, Some(600.0));
    assert_eq!(report.arms[1].prs, 0);
}

#[tokio::test]
async fn capture_to_report_treats_measured_plus_truncated_turn_as_partial_not_complete_active() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "partial active capture");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "claude", "opus", None)
        .unwrap();
    let (_exec, run) = db
        .start_execution_run(&execution.id, "worker", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    db.finish_execution_run(
        crate::work::FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(boss_protocol::ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .unwrap();

    // Terminal transcript with one measured closed turn (4000ms) plus a second
    // truncated/open turn with no closing turn_duration or assistant end_turn.
    let transcript_path = dir.path().join("partial-turns.jsonl");
    let transcript = concat!(
        r#"{"type":"user","uuid":"u1","timestamp":"2026-12-05T10:00:00Z","message":{"role":"user","content":"turn one"}}"#,
        "\n",
        r#"{"type":"system","subtype":"turn_duration","uuid":"td1","durationMs":4000,"timestamp":"2026-12-05T10:00:04Z"}"#,
        "\n",
        r#"{"type":"user","uuid":"u2","timestamp":"2026-12-05T10:00:05Z","message":{"role":"user","content":"truncated turn two"}}"#,
        "\n",
    );
    std::fs::write(&transcript_path, transcript).unwrap();

    let capture = crate::run_cost::RunCostCapture::new();
    let persisted = capture
        .capture_and_persist(&db, &execution.id, &transcript_path, Some(dir.path()))
        .await
        .unwrap();
    assert!(persisted, "capture_and_persist must persist the snapshot");

    let persisted_exec = db.get_execution(&execution.id).unwrap();
    let started: i64 = persisted_exec
        .started_at
        .as_deref()
        .expect("started_at")
        .parse()
        .unwrap();
    let records = db.usage_records_for_window(started - 10, started + 10).unwrap();
    assert_eq!(records.duration_runs.len(), 1);
    assert_eq!(
        records.duration_runs[0].agent_active_ms,
        Some(4_000),
        "capture records the closed turn's 4000ms despite the trailing truncated turn"
    );

    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(started - 10)
        .until_epoch_s(started + 10)
        .generated_at_epoch_s(started + 20)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
    let duration = report.duration.expect("duration section");
    assert_eq!(duration.complete_active.coverage.eligible, 1);
    assert_eq!(
        duration.complete_active.coverage.measured, 0,
        "truncated/unproven run must not enter complete-active quantiles"
    );
    assert_eq!(duration.complete_active.coverage.partial, 1);
    assert!(duration.complete_active.median_ms.is_none());
    assert_eq!(duration.complete_active.partial_sum_ms, Some(4_000));
    assert!(
        duration
            .notes
            .iter()
            .any(|n| n.code == boss_usage_report::duration::note::ACTIVE_TURNS_INCOMPLETE)
    );
    let active_summary = duration.active_timing.expect("active timing summary");
    assert_eq!(active_summary.executions_incomplete_turns, 1);
    assert_eq!(active_summary.turns_incomplete, 1);
    assert_eq!(
        duration
            .sleep_clean_active
            .expect("sleep_clean_active")
            .coverage
            .partial,
        1
    );
    capture.forget(&execution.id);
}

#[tokio::test(start_paused = true)]
async fn capture_and_host_timing_monitor_project_sleep_clean_and_flagged_active_to_wire() {
    use crate::host_timing::{HostTimingConfig, spawn_with_store};
    use boss_host_suspension::FakeHostClock;
    use boss_protocol::{ActiveSleepOverlap, ActiveTimingUnknownReason};
    use std::{sync::Arc, time::Duration};

    let (dir, db) = open_db();
    let base = db.host_timing_since().unwrap().unwrap() + 1;
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "active sleep monitor e2e");

    // 1. Clean execution running during [base + 2s, base + 8s] (awake).
    let clean_exec = crate::test_support::request_manual_execution(&db, &task.id);
    db.record_execution_launch_config(&clean_exec.id, "codex", SOL_MODEL, None)
        .unwrap();
    let (_, clean_run) = db
        .start_execution_run(&clean_exec.id, "worker", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    db.finish_execution_run(
        crate::work::FinishExecutionRunInput::builder()
            .execution_id(&clean_exec.id)
            .run_id(&clean_run.id)
            .execution_status(boss_protocol::ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    raw(&db)
        .execute(
            "UPDATE work_executions SET status='completed', started_at=?2, finished_at=?3, host_id='local' WHERE id=?1",
            params![clean_exec.id, (base + 2).to_string(), (base + 8).to_string()],
        )
        .unwrap();
    raw(&db)
        .execute(
            "UPDATE work_runs SET created_at=?2 WHERE id=?1",
            params![clean_run.id, (base + 2).to_string()],
        )
        .unwrap();

    // 2. Sleep-overlapping execution running during [base + 10s, base + 55s] across a 30s sleep.
    let sleep_exec = crate::test_support::request_manual_execution(&db, &task.id);
    db.record_execution_launch_config(&sleep_exec.id, "codex", SOL_MODEL, None)
        .unwrap();
    let (_, sleep_run) = db
        .start_execution_run(&sleep_exec.id, "worker", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    db.finish_execution_run(
        crate::work::FinishExecutionRunInput::builder()
            .execution_id(&sleep_exec.id)
            .run_id(&sleep_run.id)
            .execution_status(boss_protocol::ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    raw(&db)
        .execute(
            "UPDATE work_executions SET status='completed', started_at=?2, finished_at=?3, host_id='local' WHERE id=?1",
            params![sleep_exec.id, (base + 10).to_string(), (base + 55).to_string()],
        )
        .unwrap();
    raw(&db)
        .execute(
            "UPDATE work_runs SET created_at=?2 WHERE id=?1",
            params![sleep_run.id, (base + 10).to_string()],
        )
        .unwrap();

    let fmt_rfc3339 = |epoch_s: i64| {
        chrono::DateTime::<chrono::Utc>::from_timestamp(epoch_s, 0)
            .expect("valid epoch")
            .to_rfc3339()
    };
    let clean_path = dir.path().join("clean-codex.jsonl");
    std::fs::write(
        &clean_path,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "timestamp": fmt_rfc3339(base + 2),
                "ordinal": 1,
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "t-clean"}
            }),
            serde_json::json!({
                "timestamp": fmt_rfc3339(base + 8),
                "ordinal": 2,
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "t-clean", "duration_ms": 6000}
            }),
        ),
    )
    .unwrap();
    let sleep_path = dir.path().join("sleep-codex.jsonl");
    std::fs::write(
        &sleep_path,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "timestamp": fmt_rfc3339(base + 10),
                "ordinal": 1,
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "t-sleep"}
            }),
            serde_json::json!({
                "timestamp": fmt_rfc3339(base + 55),
                "ordinal": 2,
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "t-sleep", "duration_ms": 45000}
            }),
        ),
    )
    .unwrap();

    let capture = crate::run_cost::RunCostCapture::new();
    capture
        .capture_and_persist(&db, &clean_exec.id, &clean_path, Some(dir.path()))
        .await
        .unwrap();
    capture
        .capture_and_persist(&db, &sleep_exec.id, &sleep_path, Some(dir.path()))
        .await
        .unwrap();

    // Record awake bracket [base, base + 10s], sleep bracket [base + 10s, base + 55s] (30s sleep),
    // and trailing awake bracket [base + 55s, base + 60s] through HostTimingMonitor.
    let db = Arc::new(db);
    let clock = FakeHostClock::new("local", "boot-e2e", base * 1000);
    let first = spawn_with_store(
        Box::new(clock.clone()),
        HostTimingConfig::default(),
        Arc::clone(&db),
        Arc::clone(db.event_bus()),
    );
    clock.advance_awake(Duration::from_secs(10));
    first.record_shutdown("boundary").await;
    first.abort();
    clock.advance_awake(Duration::from_secs(15));
    clock.advance_asleep(Duration::from_secs(30));
    let second = spawn_with_store(
        Box::new(clock.clone()),
        HostTimingConfig::default(),
        Arc::clone(&db),
        Arc::clone(db.event_bus()),
    );
    clock.advance_awake(Duration::from_secs(5));
    second.record_shutdown("end").await;
    second.abort();

    let records = db.usage_records_for_window(base, base + 60).unwrap();
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(base)
        .until_epoch_s(base + 60)
        .generated_at_epoch_s(base + 70)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
    let wire = serde_json::to_string(&boss_protocol::FrontendEvent::TokenUsageRows { report }).unwrap();
    let boss_protocol::FrontendEvent::TokenUsageRows { report } = serde_json::from_str(&wire).unwrap() else {
        panic!("rows event");
    };

    let dur = report.duration.expect("duration section");
    // Raw complete_active retains both provider-reported totals (6s, 45s -> median 25.5s).
    assert_eq!(dur.complete_active.coverage.measured, 2);
    assert_eq!(dur.complete_active.median_ms, Some(25_500.0));
    // Sleep-clean active keeps only the clean 6s run and excludes the 45s sleep-overlapping run.
    let sleep_clean = dur.sleep_clean_active.expect("sleep_clean_active");
    assert_eq!(sleep_clean.coverage.measured, 1);
    assert_eq!(sleep_clean.coverage.excluded, 1);
    assert_eq!(sleep_clean.median_ms, Some(6_000.0));
    let summary = dur.active_timing.expect("active_timing summary");
    assert_eq!(summary.executions_sleep_clean, 1);
    assert_eq!(summary.executions_sleep_overlap_confirmed, 1);
    assert_eq!(summary.executions_sleep_overlap_unknown, 0);

    let clean_diag = dur
        .timing
        .iter()
        .find(|row| row.execution_id == clean_exec.id)
        .and_then(|row| row.active_timing.as_ref())
        .expect("clean active diagnostics");
    assert_eq!(clean_diag.sleep_overlap, ActiveSleepOverlap::Clean);
    assert!(clean_diag.unknown_reasons.is_empty());

    let sleep_diag = dur
        .timing
        .iter()
        .find(|row| row.execution_id == sleep_exec.id)
        .and_then(|row| row.active_timing.as_ref())
        .expect("sleep active diagnostics");
    assert_eq!(sleep_diag.sleep_overlap, ActiveSleepOverlap::Confirmed);
    assert_eq!(sleep_diag.raw_active_ms, Some(45_000));
    assert_eq!(sleep_diag.turns_sleep_overlap_confirmed, 1);
    assert!(
        !sleep_diag
            .unknown_reasons
            .contains(&ActiveTimingUnknownReason::AbsentBounds)
    );
    let sleep_run_timing = records
        .duration_runs
        .iter()
        .find(|run| run.execution_id == sleep_exec.id)
        .and_then(|run| run.active_timing.as_ref())
        .expect("sleep run active timing");
    assert_eq!(sleep_run_timing.turn_suspended_min_ms, Some(30_000));

    capture.forget(&clean_exec.id);
    capture.forget(&sleep_exec.id);
}

#[tokio::test(start_paused = true)]
async fn timing_monitor_restart_ledger_reaches_duration_report_and_wire() {
    use crate::host_timing::{HostTimingConfig, spawn_with_store};
    use boss_host_suspension::FakeHostClock;
    use std::{sync::Arc, time::Duration};

    let (_dir, db) = open_db();
    let base = db.host_timing_since().unwrap().unwrap() + 1;
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "corrected duration");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "codex", SOL_MODEL, None)
        .unwrap();
    raw(&db)
        .execute(
            "UPDATE work_executions SET status='completed', started_at=?2, finished_at=?3, host_id='local' WHERE id=?1",
            params![execution.id, base.to_string(), (base + 100).to_string()],
        )
        .unwrap();
    let db = Arc::new(db);
    let clock = FakeHostClock::new("local", "boot", base * 1000);
    let first = spawn_with_store(
        Box::new(clock.clone()),
        HostTimingConfig::default(),
        Arc::clone(&db),
        Arc::clone(db.event_bus()),
    );
    clock.advance_awake(Duration::from_secs(20));
    first.record_shutdown("test").await;
    first.abort();
    clock.advance_awake(Duration::from_secs(20));
    clock.advance_asleep(Duration::from_secs(40));
    let second = spawn_with_store(
        Box::new(clock.clone()),
        HostTimingConfig::default(),
        Arc::clone(&db),
        Arc::clone(db.event_bus()),
    );
    clock.advance_awake(Duration::from_secs(20));
    second.record_shutdown("test").await;
    second.abort();

    let records = db.usage_records_for_window(base, base + 1).unwrap();
    assert!(
        records.runs.is_empty(),
        "duration must not depend on token-bearing runs"
    );
    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(base)
        .until_epoch_s(base + 1)
        .generated_at_epoch_s(base + 110)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
    let json = serde_json::to_string(&boss_protocol::FrontendEvent::TokenUsageRows { report }).unwrap();
    let boss_protocol::FrontendEvent::TokenUsageRows { report } = serde_json::from_str(&json).unwrap() else {
        panic!("rows event");
    };
    let duration = report.duration.unwrap();
    assert_eq!(duration.wall.median_ms, Some(100_000.0));
    assert_eq!(duration.wall_excl_sleep.as_ref().unwrap().median_ms, Some(60_000.0));
    assert_eq!(
        duration.wall_excl_sleep_and_engine_down.as_ref().unwrap().median_ms,
        Some(40_000.0)
    );
    assert_eq!(
        duration.groups[0].wall_excl_sleep.as_ref().unwrap().coverage.measured,
        1
    );
    assert_eq!(duration.timing[0].execution_id, execution.id);
    assert_eq!(duration.timing[0].timing.engine_unavailable_min_ms, Some(60_000));
    assert_eq!(duration.host_timing_since_epoch_s, Some(base - 1));
}

#[tokio::test(start_paused = true)]
async fn report_fetch_maps_null_host_id_to_local_and_skips_reversed_timestamps() {
    use crate::host_timing::{HostTimingConfig, spawn_with_store};
    use boss_host_suspension::FakeHostClock;
    use std::{sync::Arc, time::Duration};

    let (_dir, db) = open_db();
    let base = db.host_timing_since().unwrap().unwrap() + 1;
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "null host and reversed timestamps");

    let null_host_exec = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&null_host_exec.id, "codex", SOL_MODEL, None)
        .unwrap();
    raw(&db)
        .execute(
            "UPDATE work_executions SET status='completed', started_at=?2, finished_at=?3, host_id=NULL WHERE id=?1",
            params![null_host_exec.id, base.to_string(), (base + 100).to_string()],
        )
        .unwrap();

    let reversed_exec = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&reversed_exec.id, "codex", SOL_MODEL, None)
        .unwrap();
    raw(&db)
        .execute(
            "UPDATE work_executions SET status='completed', started_at=?2, finished_at=?3, host_id=NULL WHERE id=?1",
            params![reversed_exec.id, (base + 50).to_string(), (base + 10).to_string()],
        )
        .unwrap();

    let db = Arc::new(db);
    let clock = FakeHostClock::new(boss_protocol::LOCAL_HOST_ID, "boot", base * 1000);
    let monitor = spawn_with_store(
        Box::new(clock.clone()),
        HostTimingConfig::default(),
        Arc::clone(&db),
        Arc::clone(db.event_bus()),
    );
    clock.advance_awake(Duration::from_secs(70));
    clock.advance_asleep(Duration::from_secs(30));
    monitor.record_shutdown("test").await;
    monitor.abort();

    let records = db.usage_records_for_window(base, base + 60).unwrap();
    assert_eq!(records.duration_executions.len(), 2);
    let reversed_record = records
        .duration_executions
        .iter()
        .find(|e| e.execution_id == reversed_exec.id)
        .expect("reversed execution present");
    assert!(
        reversed_record.timing.is_none(),
        "reversed timestamps must not produce timing evidence"
    );

    let query = boss_usage_report::UsageRowsQuery::builder()
        .since_epoch_s(base)
        .until_epoch_s(base + 60)
        .generated_at_epoch_s(base + 110)
        .capture_start_epoch_s(0)
        .retention_max_age_secs(14 * 86_400)
        .build();
    let report = boss_usage_report::build_usage_rows_report(&query, &records, None);
    let duration = report.duration.expect("duration section");

    let wall_excl_sleep = duration.wall_excl_sleep.as_ref().expect("sleep-excluded stat");
    assert_eq!(wall_excl_sleep.median_ms, Some(70_000.0));
    assert_eq!(wall_excl_sleep.coverage.measured, 1);
    assert_eq!(wall_excl_sleep.coverage.invalid, 1);
    assert_eq!(duration.wall.coverage.invalid, 1);

    assert_eq!(duration.timing.len(), 1);
    assert_eq!(duration.timing[0].execution_id, null_host_exec.id);
    assert_eq!(duration.timing[0].timing.host_id, boss_protocol::LOCAL_HOST_ID);
    assert_eq!(duration.timing[0].timing.wall_excl_sleep.point_ms, Some(70_000));
}
