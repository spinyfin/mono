//! End-to-end `RunCostCapture` persistence tests against `WorkDb` and the
//! report builders. Kept out of `boss-run-cost-capture` so parser/capture
//! compilation and tests never depend on `WorkDb`, and kept out of
//! `engine_lib_test` so runtime edits do not recompile these persistence cases.

use boss_cost_report as cost_report;
use boss_engine_runtime::run_cost::RunCostCapture;
use boss_protocol::RunToolCalls;
use boss_run_cost_capture_testdata::{AGY_PLANNER as AGY, CLAUDE_COMPACTED, GROK_TURNS as GROK, KIRO, KIRO_NATIVE};
use boss_work_db::WorkDb;
use boss_work_db::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
use serde_json::{Value, json};

mod turn_timing_tests;

fn bedrock_step(session: &str, part: &str) -> Value {
    json!({"session_id":session, "message_id":"message", "part_id":part,
        "model":"global.amazon.ergo-1.0", "input_tokens":11,
        "cache_write_tokens":17, "cache_read_tokens":13, "output_tokens":7,
        "is_subagent":session != "root", "is_compaction":part == "compact",
        "finish_reason":"stop"})
}

fn claude_message(id: &str, usage: Value) -> String {
    format!(
        "{}\n",
        json!({"type":"assistant","message":{"id":id,"model":"claude-opus-5-5","usage":usage}})
    )
}

fn full_usage(fresh: i64, written: i64, read: i64) -> Value {
    json!({"input_tokens":fresh,"output_tokens":1,
        "cache_creation_input_tokens":written,"cache_read_input_tokens":read})
}

fn kiro_meter(id: &str, percentage: Value) -> Value {
    json!({"id": id, "payload": {"type": "session_metadata", "key": "contextUsage",
        "executionId": "turn", "value": {"usagePercentage": percentage}}})
}

fn claude_call(ts: &str, msg_id: &str, call_id: &str, name: &str, input: Value) -> String {
    format!(
        "{}\n",
        json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": msg_id,
                "model": "claude-opus-5-5",
                "usage": {"input_tokens": 10, "output_tokens": 5, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
                "content": [{"type": "tool_use", "id": call_id, "name": name, "input": input}]
            }
        })
    )
}

fn claude_result(ts: &str, call_id: &str, content: Value) -> String {
    format!(
        "{}\n",
        json!({
            "type": "user",
            "timestamp": ts,
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": call_id, "content": content}]
            }
        })
    )
}

fn codex_fn_call(ts: &str, call_id: &str, name: &str, arguments: Value) -> String {
    format!(
        "{}\n",
        json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": arguments.to_string()
            }
        })
    )
}

fn codex_custom_call(ts: &str, call_id: &str, name: &str, input: &str) -> String {
    format!(
        "{}\n",
        json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call",
                "call_id": call_id,
                "name": name,
                "input": input
            }
        })
    )
}

fn codex_output(ts: &str, item_type: &str, call_id: &str, output: Value) -> String {
    format!(
        "{}\n",
        json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": item_type,
                "call_id": call_id,
                "output": output
            }
        })
    )
}

#[tokio::test]
async fn unreadable_subagents_directory_marks_run_usage_incomplete() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "unreadable subagents");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();

    let parent_path = dir.path().join("sess-unreadable.jsonl");
    std::fs::write(
        &parent_path,
        concat!(
            r#"{"type":"assistant","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":50,"output_tokens":9}}}"#,
            "\n",
        ),
    )
    .unwrap();
    // Make `<stem>/subagents` a regular file so `read_dir` fails
    // deterministically with ENOTDIR regardless of uid or chmod semantics,
    // and never leaves an uncleanable directory behind on panic.
    let session_dir = dir.path().join("sess-unreadable");
    std::fs::create_dir_all(&session_dir).unwrap();
    let subagents_path = session_dir.join("subagents");
    std::fs::write(&subagents_path, b"not a directory").unwrap();

    let capture = RunCostCapture::new();
    let persisted = capture
        .capture_and_persist(&db, &execution.id, &parent_path, None)
        .await
        .unwrap();
    assert!(persisted);

    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input_tokens, Some(50));
    assert_eq!(records[0].output_tokens, Some(9));
    let reason = records[0]
        .usage_unavailable
        .as_deref()
        .expect("unreadable subagents dir must set usage_unavailable");
    assert!(
        reason.contains("Subagent transcript directory unreadable"),
        "unexpected usage_unavailable reason: {reason}"
    );

    // Replacing the blocking file with a readable subagents directory on a
    // subsequent poll folds the subagent transcript and clears the marker.
    std::fs::remove_file(&subagents_path).unwrap();
    std::fs::create_dir_all(&subagents_path).unwrap();
    std::fs::write(
        subagents_path.join("agent-1.jsonl"),
        concat!(
            r#"{"type":"assistant","message":{"id":"msg-sub","model":"claude-haiku-4-5","usage":{"input_tokens":10,"output_tokens":2}}}"#,
            "\n",
        ),
    )
    .unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &parent_path, None)
        .await
        .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].input_tokens, Some(60));
    assert_eq!(records[0].output_tokens, Some(11));
    assert_eq!(records[0].usage_unavailable, None);
}

#[tokio::test]
async fn the_captured_context_shape_reaches_the_usage_rows_and_follows_the_transcript() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "context shape");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    let path = dir.path().join("session.jsonl");
    let capture = RunCostCapture::new();
    let stored = |db: &WorkDb| {
        let records = db.usage_records_for_window(0, i64::MAX).unwrap();
        let run = &records.runs[0];
        (
            run.first_call_context_tokens,
            run.first_call_cache_write_tokens,
            run.peak_context_tokens,
            run.compactions,
        )
    };

    // Before any transcript the run has no figures, so a pre-capture run reads
    // as unknown rather than as zero compactions.
    assert_eq!(stored(&db), (None, None, None, None));

    std::fs::write(&path, CLAUDE_COMPACTED).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(stored(&db), (Some(19_806), Some(19_800), Some(173_801), Some(2)));

    // A later hook that appends a larger call after the compaction raises the
    // peak; the first call is unchanged.
    let mut appended = std::fs::read_to_string(&path).unwrap();
    appended.push_str(&claude_message("late", full_usage(1, 100, 200_000)));
    std::fs::write(&path, appended).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(stored(&db), (Some(19_806), Some(19_800), Some(200_101), Some(2)));

    // A rebuild after an engine restart replays the whole file and lands on the
    // same figures.
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(stored(&db), (Some(19_806), Some(19_800), Some(200_101), Some(2)));
}

#[tokio::test]
async fn kiro_context_reaches_usage_rows_and_survives_restart_and_compaction() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Kiro context measurement");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "kiro", "amazon-ergo", None)
        .unwrap();
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "workspace", "/tmp/ws")
        .unwrap();
    let session = dir.path().join("sessions/ws/kiro-context");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(
        session.join("session.json"),
        r#"{"sessionId":"kiro-context","modelId":"amazon-ergo"}"#,
    )
    .unwrap();
    let transcript = session.join("messages.jsonl");
    let initial = format!(
        "{}\n{}\n{}",
        kiro_meter("first", json!(2)),
        kiro_meter("peak", json!(22)),
        KIRO_NATIVE
    );
    std::fs::write(&transcript, &initial).unwrap();
    let capture = RunCostCapture::new();
    for restart in [false, true] {
        if restart {
            capture.forget(&execution.id);
        }
        capture
            .capture_and_persist(&db, &execution.id, &transcript, Some(dir.path()))
            .await
            .unwrap();
        let records = db.usage_records_for_window(0, i64::MAX).unwrap();
        let run = &records.runs[0];
        assert_eq!(run.first_call_context_tokens, Some(20_000));
        assert_eq!(run.peak_context_tokens, Some(220_000));
        assert_eq!(run.compactions, Some(0));
        assert_eq!(run.input_tokens, None);
    }
    let compact = json!({"id":"compact","payload":{"type":"tombstone","kind":"summarization"}});
    std::fs::write(
        &transcript,
        format!("{initial}{compact}\n{}\n", kiro_meter("after", json!(3))),
    )
    .unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &transcript, Some(dir.path()))
        .await
        .unwrap();
    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let run = &records.runs[0];
    assert_eq!(run.first_call_context_tokens, Some(20_000));
    assert_eq!(run.peak_context_tokens, Some(220_000));
    assert_eq!(run.compactions, Some(1));
}

#[tokio::test]
async fn claude_subagent_tool_calls_fold_into_run_totals_and_persist_to_usage_records() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "tool classes");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();

    let parent = dir.path().join("sess.jsonl");
    let subagents = dir.path().join("sess").join("subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    std::fs::write(
        &parent,
        format!(
            "{}{}{}{}",
            claude_call(
                "2026-07-29T16:52:00.000Z",
                "p1",
                "tu-p1",
                "Read",
                json!({"file_path": "/a.rs"})
            ),
            claude_result("2026-07-29T16:52:01.000Z", "tu-p1", json!("parent-body")),
            claude_call(
                "2026-07-29T16:52:02.000Z",
                "p2",
                "tu-agent",
                "Agent",
                json!({"prompt": "search"})
            ),
            claude_result("2026-07-29T16:52:05.000Z", "tu-agent", json!("summary")),
        ),
    )
    .unwrap();
    std::fs::write(
        subagents.join("agent-a.jsonl"),
        format!(
            "{}{}",
            claude_call(
                "2026-07-29T16:52:03.000Z",
                "s1",
                "tu-s1",
                "Grep",
                json!({"pattern": "x"})
            ),
            claude_result("2026-07-29T16:52:04.000Z", "tu-s1", json!("sub-hit")),
        ),
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &parent, None)
        .await
        .unwrap();

    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    let stored: RunToolCalls = serde_json::from_str(
        records.runs[0]
            .tool_calls_json
            .as_deref()
            .expect("tool_calls_json persisted"),
    )
    .unwrap();
    assert_eq!(stored.file_read.calls, 1);
    assert_eq!(stored.file_read.result_bytes, "parent-body".len() as i64);
    assert_eq!(stored.search.calls, 1);
    assert_eq!(stored.search.result_bytes, "sub-hit".len() as i64);
    assert_eq!(stored.other.calls, 1);
    assert_eq!(stored.other.result_bytes, "summary".len() as i64);

    // The window report reads the same summary and attributes every round.
    let window = db.cost_records_for_window(0, i64::MAX).unwrap();
    let report = cost_report::build_window_cost_report(0, i64::MAX, &window, false, 0);
    assert_eq!(report.by_tool_class.runs_attributed, 1);
    assert_eq!(report.by_tool_class.total_tokens(), report.overall.total_tokens);

    // Restart replay produces the exact same JSON counts.
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &parent, None)
        .await
        .unwrap();
    let replayed: RunToolCalls = serde_json::from_str(
        db.usage_records_for_window(0, i64::MAX).unwrap().runs[0]
            .tool_calls_json
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replayed, stored);
}

#[tokio::test]
async fn codex_tool_calls_persist_without_usage_or_duration_records() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "codex tool calls only");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("running")
            .build(),
    )
    .unwrap();

    let rollout = dir.path().join("rollout-interrupted.jsonl");
    std::fs::write(
        &rollout,
        format!(
            "{}{}{}{}",
            codex_fn_call(
                "2026-07-29T16:52:10.000Z",
                "c1",
                "exec_command",
                json!({"cmd": "rg -n foo src"})
            ),
            codex_output(
                "2026-07-29T16:52:11.000Z",
                "function_call_output",
                "c1",
                json!("src/lib.rs:1:foo")
            ),
            codex_custom_call(
                "2026-07-29T16:52:12.000Z",
                "c2",
                "apply_patch",
                "*** Begin Patch\n*** End Patch"
            ),
            codex_output(
                "2026-07-29T16:52:13.000Z",
                "custom_tool_call_output",
                "c2",
                json!("Success")
            ),
        ),
    )
    .unwrap();

    let capture = RunCostCapture::new();
    let persisted = capture
        .capture_and_persist(&db, &execution.id, &rollout, None)
        .await
        .unwrap();
    assert!(persisted);

    let records = db.usage_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.runs.len(), 1);
    let run = &records.runs[0];
    assert_eq!(run.input_tokens, None);
    assert_eq!(run.output_tokens, None);
    assert_eq!(run.rounds, None);
    assert_eq!(run.agent_active_ms, None);
    let stored: RunToolCalls = serde_json::from_str(
        run.tool_calls_json
            .as_deref()
            .expect("tool_calls_json persisted even without usage records"),
    )
    .unwrap();
    assert_eq!(stored.search.calls, 1);
    assert_eq!(stored.search.result_bytes, "src/lib.rs:1:foo".len() as i64);
    assert_eq!(stored.edit.calls, 1);
    assert_eq!(stored.edit.result_bytes, "Success".len() as i64);
}

#[tokio::test]
async fn bedrock_sidecar_replays_into_exact_metered_cost_and_live_capture_can_stop() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Bedrock usage");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "bedrock", "global.amazon.ergo-1.0", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    // A retained sidecar is sufficient even if the primary journal was lost.
    let journal = dir.path().join("acp-journal.jsonl");
    let sidecar = dir.path().join("usage.jsonl");
    let root = bedrock_step("root", "first").to_string() + "\n";
    let child = bedrock_step("child", "first").to_string() + "\n";
    std::fs::write(&sidecar, format!("{root}{child}{root}")).unwrap();
    let capture = RunCostCapture::new();
    for restart in [false, false, true] {
        if restart {
            capture.forget(&execution.id);
        }
        capture
            .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
            .await
            .unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        let report = cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
        assert_eq!(report.overall.input_tokens, Some(22));
        assert_eq!(report.overall.cache_creation_tokens, Some(34));
        assert_eq!(report.overall.cache_read_tokens, Some(26));
        assert_eq!(report.overall.output_tokens, Some(14));
        assert_eq!(report.overall.total_tokens, 96);
        assert!((report.overall.estimated_usd.unwrap() - 0.00010728).abs() < 1e-12);
        assert_eq!(report.overall.subscription_estimated_usd, None);
        assert!(!report.overall.tokens_partial);
        assert_eq!(report.by_driver[0].label, "bedrock");
        assert!(report.pricing_gaps.is_empty());
        let task_report = cost_report::build_task_cost_report(&task.id, None, "Bedrock", &records, true, 0);
        assert_eq!(task_report.overall, report.overall);
        assert_eq!(task_report.by_execution[0].models, ["global.amazon.ergo-1.0"]);
        let usage = db.usage_records_for_window(0, i64::MAX).unwrap();
        let epoch = usage.runs[0].run_created_at_epoch_s;
        let query = boss_usage_report::UsageRowsQuery::builder()
            .since_epoch_s(epoch - 1)
            .until_epoch_s(epoch + 3600)
            .generated_at_epoch_s(epoch + 3600)
            .capture_start_epoch_s(0)
            .retention_max_age_secs(86_400)
            .build();
        let rows =
            boss_usage_report::build_usage_rows_report(&query, &usage, Some(&boss_cost_pricing::RateTableUsdEstimator));
        assert_eq!(rows.overall.input_tokens, Some(22));
        assert_eq!(rows.overall.estimated_usd, report.overall.estimated_usd);
        let series_records = db.usage_series_records_for_window(epoch - 1, epoch + 3600).unwrap();
        for dimension in [
            boss_protocol::UsageDimension::Driver,
            boss_protocol::UsageDimension::Model,
        ] {
            let query = boss_usage_report::UsageSeriesQuery::builder()
                .since_epoch_s(epoch - 1)
                .until_epoch_s(epoch + 3600)
                .generated_at_epoch_s(epoch + 3600)
                .capture_start_epoch_s(0)
                .completed_at_start_epoch_s(0)
                .retention_max_age_secs(86_400)
                .group_by(dimension)
                .build();
            let series = boss_usage_report::build_usage_series_report(
                &query,
                &series_records,
                Some(&boss_cost_pricing::RateTableUsdEstimator),
            );
            let cell = &series.buckets[0].cells[0];
            assert_eq!(cell.measurement.input_tokens, Some(22));
            assert_eq!(cell.measurement.cache_creation_tokens, Some(34));
            assert_eq!(cell.measurement.estimated_usd, report.overall.estimated_usd);
        }
    }
    db.set_metadata("bedrock_usage_capture", "false").unwrap();
    std::fs::write(&sidecar, &root).unwrap();
    assert!(
        !capture
            .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
            .await
            .unwrap()
    );
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].output_tokens,
        Some(14)
    );
    db.set_metadata("bedrock_usage_capture", "true").unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
        .await
        .unwrap();
    // Truncation replaces the previous total rather than accumulating it.
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].output_tokens,
        Some(7)
    );
}

#[tokio::test]
async fn openrouter_sidecars_record_tokens_and_per_provider_requests_once() {
    const MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "OpenRouter usage");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "openrouter", MODEL, None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    // OpenRouter runs are not Bedrock runs: that switch must not drop them.
    db.set_metadata("bedrock_usage_capture", "false").unwrap();
    let journal = dir.path().join("acp-journal.jsonl");
    let usage = json!({"session_id":"root", "message_id":"message", "part_id":"first", "model":MODEL,
        "input_tokens":40, "cache_write_tokens":0, "cache_read_tokens":60, "output_tokens":10,
        "reasoning_tokens":10, "is_subagent":false, "is_compaction":false, "finish_reason":"stop"});
    std::fs::write(dir.path().join("usage.jsonl"), format!("{usage}\n")).unwrap();
    let throttled = json!({"status":429, "error_class":"rate_limited", "serving_provider":null});
    let succeeded = json!({"status":200, "error_class":null, "serving_provider":"Morph",
        "reported_cost_nanos":123450, "prompt_tokens":100, "cached_tokens":60,
        "cache_write_tokens":0, "completion_tokens":20});
    let log = dir.path().join("openrouter-requests.jsonl");
    std::fs::write(&log, format!("{throttled}\n{succeeded}\n")).unwrap();

    let capture = RunCostCapture::new();
    let requests = |db: &WorkDb| {
        db.provider_requests_for_execution(&execution.id)
            .unwrap()
            .into_iter()
            .map(|(_, row)| {
                (
                    row.serving_provider,
                    row.requests,
                    row.throttled,
                    row.reported_cost_nanos,
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = vec![(String::new(), 1, 1, 0), ("Morph".to_owned(), 1, 0, 123_450)];
    for restart in [false, false, true] {
        if restart {
            capture.forget(&execution.id);
        }
        capture
            .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
            .await
            .unwrap();
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records[0].input_tokens, Some(100), "stored input is gross");
        let report = cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
        assert_eq!(report.overall.input_tokens, Some(40));
        assert_eq!(report.overall.cache_read_tokens, Some(60));
        assert_eq!(report.overall.output_tokens, Some(20), "output includes reasoning");
        assert_eq!(report.overall.total_tokens, 120);
        assert_eq!(report.by_driver[0].label, "openrouter");
        assert_eq!(requests(&db), expected);
    }

    // The driver's own switch stops recording, and keeps what is stored.
    let _off = boss_engine_driver::test_support::openrouter::enabled(false);
    std::fs::write(&log, format!("{throttled}\n{succeeded}\n{succeeded}\n")).unwrap();
    assert!(
        !capture
            .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
            .await
            .unwrap()
    );
    assert_eq!(requests(&db), expected);
}

#[tokio::test]
async fn completed_native_runs_are_durable_and_reported_by_driver() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let capture = RunCostCapture::new();
    for (driver, fixture, model) in [("grok", GROK, "grok-4.5-build"), ("agy", AGY, "gemini-3.8-flash-low")] {
        let task = create_test_chore(&db, &product, driver);
        let execution = create_ready_chore_execution(&db, &task.id);
        db.record_execution_launch_config(&execution.id, driver, model, None)
            .unwrap();
        db.create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("completed")
                .build(),
        )
        .unwrap();
        let path = dir.path().join(format!("{driver}.jsonl"));
        std::fs::write(&path, fixture).unwrap();
        for _ in 0..2 {
            capture
                .capture_and_persist(&db, &execution.id, &path, None)
                .await
                .unwrap();
        }
        // Replaying after an engine restart is also assignment, not addition.
        capture.forget(&execution.id);
        capture
            .capture_and_persist(&db, &execution.id, &path, None)
            .await
            .unwrap();
    }
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|row| row.run_status == "completed" && row.usage_unavailable.is_none())
    );
    let report = cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
    assert_eq!(report.by_driver.len(), 2);
    for (driver, total) in [("grok", 27177), ("agy", 28780)] {
        let bucket = report.by_driver.iter().find(|bucket| bucket.label == driver).unwrap();
        assert_eq!(bucket.measurement.total_tokens, total);
        assert_eq!(bucket.measurement.runs_measured, 1);
        assert_eq!(bucket.measurement.cache_creation_tokens, None);
        assert!(bucket.measurement.tokens_partial);
        assert_eq!(bucket.measurement.estimated_usd, None);
    }
    // Fixture models are not in the rate table, so they remain unknown-model
    // gaps. Missing cache writes alone do not make grok or agy runs tokens_incomplete.
    assert_eq!(report.pricing_gaps, ["gemini-3.8-flash-low", "grok-4.5-build"]);
    assert!(report.overall.estimated_usd_partial);
    assert_eq!(report.overall.unpriced_tokens, Some(55957));
    assert_eq!(report.overall.total_tokens, 55957);
    assert_eq!(
        serde_json::to_value(&report).unwrap()["overall"]["cache_creation_tokens"],
        Value::Null
    );
}

#[tokio::test]
async fn missing_usage_is_visible_and_a_late_measurement_clears_the_reason() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "missing usage");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "agy", "gemini-3.8-flash-low", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert!(
        records[0].usage_unavailable.is_some(),
        "even a missing transcript is visible"
    );
    let path = dir.path().join("usage.jsonl");
    std::fs::write(&path, "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":1}\n").unwrap();
    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    let report = cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
    assert_eq!(report.overall.runs_unmeasured, 1);
    assert_eq!(report.overall.runs_zero, 0);
    assert_eq!(report.overall.input_tokens, None);
    assert_eq!(report.overall.usage_unavailable.len(), 1);
    std::fs::write(&path, AGY).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].input_tokens, Some(20570));
    assert_eq!(records[0].usage_unavailable, None);
    std::fs::write(&path, "").unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].input_tokens, None);
    assert!(
        records[0].usage_unavailable.is_some(),
        "truncation must not erase the missing-usage reason"
    );
}

#[tokio::test]
async fn model_less_agy_snapshots_keep_the_launch_model_until_observed_or_mixed() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "launch model");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "agy", "gemini-launch", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    let path = dir.path().join("agy.jsonl");
    let capture = RunCostCapture::new();
    let step = |index: i64, model: Option<&str>| {
        let mut value = json!({"type":"PLANNER_RESPONSE","source":"MODEL","step_index":index,
            "input_tokens":10,"output_tokens":5,"cache_read_tokens":0});
        if let Some(model) = model {
            value["model"] = json!(model);
        }
        format!("{value}\n")
    };
    let model_of_report = |db: &WorkDb| {
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        let report = cost_report::build_window_cost_report(0, i64::MAX, &records, true, 0);
        (
            records[0].model.clone(),
            report
                .by_model
                .iter()
                .map(|bucket| bucket.label.clone())
                .collect::<Vec<_>>(),
        )
    };

    // Model-less full replacement stores NULL; readers fall back to the launch
    // model (so pricing and grouping agree) and flag `model_from_launch_tuple`.
    std::fs::write(&path, step(1, None)).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let (model, labels) = model_of_report(&db);
    assert_eq!(model, None, "inferred model is not persisted as if observed");
    assert_eq!(labels, vec!["gemini-launch".to_owned()]);
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(
        boss_usage_report::priceable_run_model(records[0].model.as_deref(), records[0].execution_model.as_deref()),
        Some("gemini-launch"),
        "a model-less native full-replacement run is priced at the launch model"
    );

    // Live-tail: an observed step appended to the same capture replaces the
    // launch-model fallback while keeping the earlier model-less row.
    let mut live_tail = std::fs::read_to_string(&path).unwrap();
    live_tail.push_str(&step(2, Some("gemini-observed")));
    std::fs::write(&path, live_tail).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let (model, labels) = model_of_report(&db);
    assert_eq!(model.as_deref(), Some("gemini-observed"));
    assert_eq!(labels, vec!["gemini-observed".to_owned()]);

    // An observed model takes precedence over the launch model.
    std::fs::write(&path, step(1, Some("gemini-observed"))).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(model_of_report(&db).0.as_deref(), Some("gemini-observed"));

    // Mixed observed models store the mixed sentinel rather than reverting to the launch model.
    std::fs::write(
        &path,
        format!("{}{}", step(1, Some("gemini-observed")), step(2, Some("gemini-other"))),
    )
    .unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let (mixed_model, _) = model_of_report(&db);
    assert_eq!(mixed_model.as_deref(), Some(boss_protocol::MIXED_MODEL_SENTINEL));
    let mixed_records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(
        boss_usage_report::priceable_run_model(
            mixed_records[0].model.as_deref(),
            mixed_records[0].execution_model.as_deref()
        ),
        None,
        "mixed-model runs stay unpriced"
    );

    // A model-less row alongside one observed model keeps the observed model.
    std::fs::write(&path, format!("{}{}", step(1, None), step(2, Some("gemini-observed")))).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(model_of_report(&db).0.as_deref(), Some("gemini-observed"));
    let mut appended = std::fs::read_to_string(&path).unwrap();
    appended.push_str(&step(3, None));
    std::fs::write(&path, appended).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(model_of_report(&db).0.as_deref(), Some("gemini-observed"));

    // A Grok turn spread across several models clears the launch model.
    let grok = json!({"method":"session/update","params":{"update":{
        "sessionUpdate":"turn_completed","prompt_id":"p1",
        "usage":{"inputTokens":10,"cachedReadTokens":0,"outputTokens":5,"modelCalls":2,
            "modelUsage":{"grok-a":{},"grok-b":{}}}}}});
    std::fs::write(&path, format!("{grok}\n")).unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(
        model_of_report(&db).0.as_deref(),
        Some(boss_protocol::MIXED_MODEL_SENTINEL)
    );
}

#[tokio::test]
async fn captured_kiro_fixture_folds_overlapping_records_across_resume_and_replay_with_null_tokens() {
    use boss_engine_storage_values::provider_credits::{
        ProviderCreditBasis, ProviderCreditPortion, ProviderCreditSource, ProviderCreditUnit,
    };

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro captured credits");
    let execution = create_ready_chore_execution(&db, &chore.id);
    db.record_execution_launch_config(
        &execution.id,
        "kiro",
        "claude-sonnet-5.5",
        Some(boss_protocol::EffortLevel::Small),
    )
    .unwrap();
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("kiro-sess-1");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    let lines: Vec<&str> = KIRO.lines().collect();

    let capture = RunCostCapture::new();

    // Turn 1 only, before any cumulative session_usage: overlapping
    // turn_completion + metadata.meteringUsage + usage_summary fold to one turn.
    std::fs::write(&path, format!("{}\n", lines[..4].join("\n"))).unwrap();
    assert!(
        capture
            .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
            .await
            .unwrap()
    );
    let after_turn1 = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert_eq!(after_turn1.unit, ProviderCreditUnit::KiroCredit);
    assert!((after_turn1.main.unwrap() - 0.05240020187396351).abs() < 1e-12);
    assert_eq!(after_turn1.auxiliary, None, "unrecorded portions stay unknown");
    assert_eq!(after_turn1.delegated, None, "unrecorded portions stay unknown");
    assert_eq!(after_turn1.basis, Some(ProviderCreditBasis::TurnSum));
    let rows_turn1 = db.provider_credit_rows(&run.id).unwrap();
    assert_eq!(rows_turn1.len(), 1);
    assert_eq!(rows_turn1[0].entry.source, ProviderCreditSource::UsageSummary);
    assert_eq!(rows_turn1[0].cli_version.as_deref(), Some("3.8.1"));

    // Resume through turn 2 (with 1-ULP float difference + cumulative session_usage).
    std::fs::write(&path, format!("{}\n", lines[..8].join("\n"))).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_turn2 = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_turn2.main.unwrap() - 0.06481525749585405).abs() < 1e-12);
    assert_eq!(after_turn2.basis, Some(ProviderCreditBasis::SessionCumulative));
    assert_eq!(after_turn2.auxiliary, None);

    // Append turn 3 + creditSplit cumulative breakdown.
    std::fs::write(&path, KIRO).unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_turn3 = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_turn3.main.unwrap() - 0.0891193294527363).abs() < 1e-12);
    assert!((after_turn3.auxiliary.unwrap() - 0.0058450264013267).abs() < 1e-12);
    assert_eq!(after_turn3.delegated, Some(0.0));
    assert_eq!(after_turn3.basis, Some(ProviderCreditBasis::SessionCumulative));

    // Engine restart replay: forgetting the in-memory tail and re-ingesting the
    // entire transcript must be idempotent and keep every token column NULL.
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.run_provider_credits(&run.id).unwrap().unwrap(), after_turn3);

    let stored_rows = db.provider_credit_rows(&run.id).unwrap();
    // 3 cumulative portions (main, auxiliary, delegated) + 3 distinct turns.
    assert_eq!(stored_rows.len(), 6);
    assert!(
        stored_rows
            .iter()
            .filter(|row| row.turn_id.is_none())
            .all(|row| row.entry.source == ProviderCreditSource::CreditSplit
                && row.cli_version.as_deref() == Some("3.8.1"))
    );
    assert!(
        stored_rows
            .iter()
            .filter(|row| row.turn_id.is_some())
            .all(|row| row.entry.source == ProviderCreditSource::UsageSummary
                && row.entry.portion == ProviderCreditPortion::Main)
    );

    let cost_records = db.cost_records_for_work_item(&chore.id).unwrap();
    assert_eq!(cost_records.len(), 1);
    let record = &cost_records[0];
    assert_eq!(record.model.as_deref(), Some("claude-sonnet-5.5"));
    assert_eq!(
        (
            record.input_tokens,
            record.output_tokens,
            record.cache_creation_tokens,
            record.cache_read_tokens
        ),
        (None, None, None, None),
        "token classes must stay SQL NULL (unknown), never 0 or context estimates"
    );
    assert_eq!(record.provider_credits.as_ref(), Some(&after_turn3));

    // Truncation replaces obsolete rows instead of keeping stale creditSplit data.
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "truncated-usage",
                "payload": {
                    "type": "usage_summary",
                    "sessionId": "kiro-sess-1",
                    "turnId": "turn-fresh",
                    "promptTurnSummaries": [{"unit": "credit", "usage": 0.015}]
                }
            })
        ),
    )
    .unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_truncation = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_truncation.main.unwrap() - 0.015).abs() < 1e-12);
    assert_eq!(after_truncation.auxiliary, None);
    assert_eq!(after_truncation.delegated, None);
    assert_eq!(after_truncation.basis, Some(ProviderCreditBasis::TurnSum));
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);
}

#[tokio::test]
async fn kiro_partial_portions_and_sibling_session_json_stay_separate_and_contained() {
    use boss_engine_storage_values::provider_credits::{ProviderCreditPortion, ProviderCreditSource};

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro partial portions");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("sess-partial");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(
        session_dir.join("session.json"),
        serde_json::to_string(&json!({
            "sessionId": "sess-partial",
            "modelId": "claude-opus-5.5",
            "_meta": {"kiro": {"cliVersion": "3.8.1"}}
        }))
        .unwrap(),
    )
    .unwrap();
    let path = session_dir.join("messages.jsonl");
    // Only auxiliary and delegated recorded (main absent/null): main stays None.
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "partial-split",
                "payload": {
                    "type": "session_metadata",
                    "key": "creditSplit",
                    "value": {"main": null, "auxiliary": 0.0042, "delegated": 0.011}
                }
            })
        ),
    )
    .unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();

    let credits = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert_eq!(credits.main, None);
    assert_eq!(credits.basis, None);
    assert!((credits.auxiliary.unwrap() - 0.0042).abs() < 1e-12);
    assert!((credits.delegated.unwrap() - 0.011).abs() < 1e-12);

    let rows = db.provider_credit_rows(&run.id).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.session_id == "sess-partial"
        && row.cli_version.as_deref() == Some("3.8.1")
        && row.entry.source == ProviderCreditSource::CreditSplit));
    assert!(
        rows.iter()
            .any(|row| row.entry.portion == ProviderCreditPortion::Auxiliary)
    );
    assert!(
        rows.iter()
            .any(|row| row.entry.portion == ProviderCreditPortion::Delegated)
    );

    let cost_records = db.cost_records_for_work_item(&chore.id).unwrap();
    assert_eq!(cost_records[0].model.as_deref(), Some("claude-opus-5.5"));
    assert_eq!(cost_records[0].input_tokens, None);
}

#[tokio::test]
async fn kiro_verbatim_native_fixture_derives_session_id_from_transcript_path() {
    use boss_engine_storage_values::provider_credits::{ProviderCreditBasis, ProviderCreditSource, ProviderCreditUnit};

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro verbatim native");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("path-derived-sess");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    std::fs::write(&path, KIRO_NATIVE).unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();

    let credits = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert_eq!(credits.unit, ProviderCreditUnit::KiroCredit);
    assert!((credits.main.unwrap() - 0.0891193294527363).abs() < 1e-12);
    assert!((credits.auxiliary.unwrap() - 0.0058450264013267).abs() < 1e-12);
    assert_eq!(credits.delegated, Some(0.0));
    assert_eq!(credits.basis, Some(ProviderCreditBasis::SessionCumulative));

    let rows = db.provider_credit_rows(&run.id).unwrap();
    assert_eq!(rows.len(), 4);
    assert!(
        rows.iter().all(|row| row.session_id == "path-derived-sess"),
        "all rows must inherit session id from parent directory of messages.jsonl: {rows:?}"
    );
    assert!(rows.iter().any(
        |row| row.turn_id.as_deref() == Some("turn-read") && row.entry.source == ProviderCreditSource::UsageSummary
    ));
}

#[tokio::test]
async fn kiro_credit_replacement_survives_restart_for_truncated_and_empty_transcripts() {
    use boss_engine_storage_values::provider_credits::ProviderCreditBasis;

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro restart replacement");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("kiro-sess-1");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    std::fs::write(&path, KIRO).unwrap();

    // Initial full capture.
    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 6);

    // Simulate engine restart (fresh RunCostCapture) after transcript truncation
    // to a smaller non-empty transcript: stale cumulative/aux/delegated rows
    // must be removed, matching live truncation.
    let restarted = RunCostCapture::new();
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "truncated-usage",
                "payload": {
                    "type": "usage_summary",
                    "sessionId": "kiro-sess-1",
                    "turnId": "turn-fresh",
                    "promptTurnSummaries": [{"unit": "credit", "usage": 0.015}]
                }
            })
        ),
    )
    .unwrap();
    restarted
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_restart_truncate = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_restart_truncate.main.unwrap() - 0.015).abs() < 1e-12);
    assert_eq!(after_restart_truncate.auxiliary, None);
    assert_eq!(after_restart_truncate.delegated, None);
    assert_eq!(after_restart_truncate.basis, Some(ProviderCreditBasis::TurnSum));
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);

    // An unreadable/missing transcript on a fresh tail must NEVER clear
    // persisted credits.
    let restarted_unreadable = RunCostCapture::new();
    let missing = session_dir.join("missing.jsonl");
    assert!(
        restarted_unreadable
            .capture_and_persist(&db, &execution.id, &missing, Some(dir.path()))
            .await
            .is_err()
    );
    assert_eq!(
        db.run_provider_credits(&run.id).unwrap().unwrap(),
        after_restart_truncate
    );

    // Simulate engine restart after truncation to a verified-empty transcript:
    // persisted credit rows and headline columns must be cleared.
    let restarted_empty = RunCostCapture::new();
    std::fs::write(&path, "").unwrap();
    restarted_empty
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.run_provider_credits(&run.id).unwrap(), None);
    assert!(db.provider_credit_rows(&run.id).unwrap().is_empty());
}

#[tokio::test]
async fn kiro_credit_replacement_survives_transient_db_failure_for_nonempty_and_empty_truncation() {
    use boss_engine_storage_values::provider_credits::ProviderCreditBasis;

    let (_db_dir, db) = open_db();
    let product = create_product(&db);
    let chore = create_test_chore(&db, &product, "kiro transient retry");
    let execution = create_ready_chore_execution(&db, &chore.id);
    let (_, run) = db
        .start_execution_run(&execution.id, "w", "repo", "l", "ws", "/tmp/ws")
        .unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("sessions").join("ws-key").join("kiro-sess-1");
    std::fs::create_dir_all(&session_dir).unwrap();
    let path = session_dir.join("messages.jsonl");
    std::fs::write(&path, KIRO).unwrap();

    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 6);

    // 1. Non-empty truncation + transient DB failure after poll detected truncation.
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "id": "truncated-usage",
                "payload": {
                    "type": "usage_summary",
                    "sessionId": "kiro-sess-1",
                    "turnId": "turn-retry",
                    "promptTurnSummaries": [{"unit": "credit", "usage": 0.022}]
                }
            })
        ),
    )
    .unwrap();
    capture.set_credit_sync_blocked_for_test(true);
    let err = capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap_err();
    assert!(err.is_transient(), "expected transient error, got {err}");
    // Stale rows are still present until retry commits.
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 6);

    // Retry with no new file change: pending replacement must still flush.
    capture.set_credit_sync_blocked_for_test(false);
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    let after_retry = db.run_provider_credits(&run.id).unwrap().unwrap();
    assert!((after_retry.main.unwrap() - 0.022).abs() < 1e-12);
    assert_eq!(after_retry.auxiliary, None);
    assert_eq!(after_retry.delegated, None);
    assert_eq!(after_retry.basis, Some(ProviderCreditBasis::TurnSum));
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);

    // 2. Empty truncation + transient DB failure after poll detected truncation.
    std::fs::write(&path, "").unwrap();
    capture.set_credit_sync_blocked_for_test(true);
    let err = capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap_err();
    assert!(err.is_transient(), "expected transient error, got {err}");
    assert_eq!(db.provider_credit_rows(&run.id).unwrap().len(), 1);

    capture.set_credit_sync_blocked_for_test(false);
    capture
        .capture_and_persist(&db, &execution.id, &path, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(db.run_provider_credits(&run.id).unwrap(), None);
    assert!(db.provider_credit_rows(&run.id).unwrap().is_empty());
}

#[tokio::test]
async fn recapture_if_present_is_noop_after_forget_and_does_not_share_tails() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "recapture isolation");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "claude", "claude-sonnet-4-5", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("completed")
            .build(),
    )
    .unwrap();
    let path = dir.path().join("claude.jsonl");
    let first = concat!(
        r#"{"type":"assistant","message":{"id":"msg-1","model":"claude-sonnet-4-5","usage":{"input_tokens":10,"output_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
        "\n",
    );
    std::fs::write(&path, first).unwrap();
    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].input_tokens,
        Some(10)
    );

    let more = format!(
        "{first}{}\n",
        r#"{"type":"assistant","message":{"id":"msg-2","model":"claude-sonnet-4-5","usage":{"input_tokens":20,"output_tokens":4,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#
    );
    std::fs::write(&path, more).unwrap();

    let other = RunCostCapture::new();
    assert!(
        !other
            .recapture_if_present(&db, &execution.id, &path, None)
            .await
            .unwrap(),
        "a fresh instance must not inherit another capture's tail"
    );
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].input_tokens,
        Some(10)
    );

    capture.forget(&execution.id);
    assert!(
        !capture
            .recapture_if_present(&db, &execution.id, &path, None)
            .await
            .unwrap(),
        "forgotten executions must not resurrect a tail"
    );
    assert_eq!(
        db.cost_records_for_window(0, i64::MAX).unwrap()[0].input_tokens,
        Some(10)
    );
}

#[tokio::test]
async fn bedrock_journal_records_whether_any_readable_text_arrived_per_run() {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let task = create_test_chore(&db, &product, "Bedrock readable text");
    let execution = create_ready_chore_execution(&db, &task.id);
    db.record_execution_launch_config(&execution.id, "bedrock", "global.amazon.ergo-1.0", None)
        .unwrap();
    db.create_run(
        boss_protocol::CreateRunInput::builder()
            .execution_id(&execution.id)
            .agent_id("worker")
            .status("running")
            .build(),
    )
    .unwrap();
    assert_eq!(
        db.run_readable_text_arrived(&execution.id).unwrap(),
        None,
        "a fresh run starts with readable_text_arrived = NULL"
    );

    let journal = dir.path().join("acp-journal.jsonl");
    let sidecar = dir.path().join("usage.jsonl");
    std::fs::write(&sidecar, bedrock_step("ses_1", "step_1").to_string() + "\n").unwrap();

    // 1. Sidecar alone (missing journal) leaves readable_text_arrived unknown (NULL).
    let capture = RunCostCapture::new();
    capture
        .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(
        db.run_readable_text_arrived(&execution.id).unwrap(),
        None,
        "usage sidecar without a journal must not claim readable text was absent"
    );

    // 2. Recorded journal with only two-newline blank messages and tool calls records Some(false).
    let wire = |seq: u64, dir: &str, line: serde_json::Value| {
        serde_json::json!({
            "seq": seq,
            "ts_ms": 1_798_266_384_000_u64 + seq,
            "dir": dir,
            "line": line.to_string(),
        })
        .to_string()
    };
    let mut blank_journal = vec![
        wire(
            1,
            "to_agent",
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": "/ws"}}),
        ),
        wire(
            2,
            "from_agent",
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "ses_1"}}),
        ),
        wire(
            3,
            "to_agent",
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {"sessionId": "ses_1", "prompt": [{"type": "text", "text": "Fix it."}]}}),
        ),
        wire(
            4,
            "from_agent",
            serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_1", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "\n\n"}}}}),
        ),
        wire(
            5,
            "from_agent",
            serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_1", "update": {"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "bash", "status": "completed", "rawInput": {"command": "jj status"}}}}),
        ),
        wire(
            6,
            "from_agent",
            serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_1", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m2", "content": {"type": "text", "text": "\n\n"}}}}),
        ),
        wire(
            7,
            "from_agent",
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": {"stopReason": "end_turn"}}),
        ),
    ];
    std::fs::write(&journal, blank_journal.join("\n") + "\n").unwrap();
    capture.forget(&execution.id);
    capture
        .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(
        db.run_readable_text_arrived(&execution.id).unwrap(),
        Some(false),
        "journal with only two-newline blank messages and tool calls must record false"
    );

    // 3. Appending a readable message chunk updates readable_text_arrived to Some(true).
    blank_journal.push(wire(
        8,
        "from_agent",
        serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "ses_1", "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m3", "content": {"type": "text", "text": "All checks green."}}}}),
    ));
    std::fs::write(&journal, blank_journal.join("\n") + "\n").unwrap();
    capture
        .capture_and_persist(&db, &execution.id, &journal, Some(dir.path()))
        .await
        .unwrap();
    assert_eq!(
        db.run_readable_text_arrived(&execution.id).unwrap(),
        Some(true),
        "readable assistant message text must update readable_text_arrived to true"
    );
}
