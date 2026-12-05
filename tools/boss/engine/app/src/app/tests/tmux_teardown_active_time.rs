use super::*;
use boss_tmux::Tmux;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

fn rfc3339_offset_ms(offset_ms: i64) -> String {
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    chrono::DateTime::from_timestamp_millis(now_ms + offset_ms)
        .unwrap()
        .to_rfc3339()
}

fn read_active_ms(db: &WorkDb, exec: &str) -> Option<i64> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT agent_active_ms FROM work_runs WHERE execution_id = ?1",
            [exec],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn codex_open_turn_is_interrupted_and_native_abort_timing_persisted_before_kill() {
    let (state, _dir) = test_server_state();
    let db = state.work_db.as_ref();
    let product = create_product(db);
    let item = create_active_chore(db, &product, "capture Codex final turn");
    let exec = seed_tmux_run(db, &item, "boss-codex-timing", "tok-codex-timing", 4_194_303);
    db.record_execution_launch_config(&exec, "codex", "gpt-6.2-sol", None)
        .unwrap();
    let home = boss_engine_driver::codex::codex_home_for_run(&exec).unwrap();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let path = home.join("sessions/rollout.jsonl");
    let base_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64 - 5_000;
    let start_ts = chrono::DateTime::from_timestamp_millis(base_ms).unwrap().to_rfc3339();
    let end_ts = chrono::DateTime::from_timestamp_millis(base_ms + 2_500)
        .unwrap()
        .to_rfc3339();
    std::fs::write(
        &path,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "event_msg",
                "timestamp": start_ts,
                "payload": {"type": "task_started", "turn_id": "turn"}
            }),
            serde_json::json!({
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {"total_token_usage": {"input_tokens": 1, "output_tokens": 2}}}
            }),
        ),
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    let runner = ScriptedTmuxRunner::new(
        "tok-codex-timing",
        Some(Box::new(move || {
            let mut transcript = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                transcript,
                "{}",
                serde_json::json!({
                    "type": "event_msg",
                    "timestamp": end_ts,
                    "payload": {"type": "turn_aborted", "turn_id": "turn", "duration_ms": 2501}
                })
            )
            .unwrap();
        })),
    );
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    assert_eq!(read_active_ms(db, &exec), Some(2501));
    assert!(runner.recorded_escape_at().unwrap() < runner.recorded_kill_at().unwrap());
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn claude_open_turn_is_interrupted_and_timing_persisted_before_kill() {
    let (state, dir) = test_server_state();
    let db = state.work_db.as_ref();
    let product = create_product(db);
    let item = create_active_chore(db, &product, "capture final turn");
    let exec = seed_tmux_run(db, &item, "boss-timing", "tok-timing", 4_194_303);
    db.record_execution_launch_config(&exec, "claude", "sonnet", None)
        .unwrap();
    let path = dir.path().join("claude.jsonl");
    let base_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64 - 5_000;
    let start_ts = chrono::DateTime::from_timestamp_millis(base_ms).unwrap().to_rfc3339();
    let end_ts = chrono::DateTime::from_timestamp_millis(base_ms + 2_500)
        .unwrap()
        .to_rfc3339();
    std::fs::write(
        &path,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "user",
                "uuid": "prompt",
                "timestamp": start_ts,
                "message": {"role": "user", "content": "work"}
            }),
            serde_json::json!({
                "type": "assistant",
                "message": {"id": "msg", "model": "sonnet", "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 2}}
            }),
        ),
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    let runner = ScriptedTmuxRunner::new(
        "tok-timing",
        Some(Box::new(move || {
            let mut transcript = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                transcript,
                "{}",
                serde_json::json!({
                    "type": "user",
                    "uuid": "interrupted",
                    "timestamp": end_ts,
                    "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}
                })
            )
            .unwrap();
        })),
    );
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    assert_eq!(read_active_ms(db, &exec), Some(2500));
    assert!(runner.recorded_escape_at().unwrap() < runner.recorded_kill_at().unwrap());
}

#[tokio::test]
async fn dead_claude_turn_captures_timing_without_interrupt() {
    let (state, dir) = test_server_state();
    let db = state.work_db.as_ref();
    let product = create_product(db);
    let item = create_active_chore(db, &product, "capture dead turn");
    let exec = seed_tmux_run(db, &item, "boss-timing-dead", "tok-timing-dead", 4_194_303);
    db.record_execution_launch_config(&exec, "claude", "sonnet", None)
        .unwrap();
    let path = dir.path().join("claude.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"finished\",\"durationMs\":1234}\n",
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    let runner = ScriptedTmuxRunner::dead_pane("tok-timing-dead");
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    assert_eq!(read_active_ms(db, &exec), Some(1234));
    assert!(runner.recorded_escape_at().is_none());
}

#[tokio::test]
async fn claude_end_turn_drains_native_turn_duration_without_interrupt() {
    let (state, dir) = test_server_state();
    let db = state.work_db.as_ref();
    let product = create_product(db);
    let item = create_active_chore(db, &product, "drain native turn_duration");
    let exec = seed_tmux_run(db, &item, "boss-timing-drain", "tok-timing-drain", 4_194_303);
    db.record_execution_launch_config(&exec, "claude", "sonnet", None)
        .unwrap();
    let path = dir.path().join("claude.jsonl");
    std::fs::write(
        &path,
        concat!(
            "{\"type\":\"user\",\"uuid\":\"prompt\",\"timestamp\":\"2026-12-04T17:33:10.713Z\",\"message\":{\"role\":\"user\",\"content\":\"work\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-12-04T17:33:10.772Z\",\"message\":{\"id\":\"msg\",\"model\":\"sonnet\",\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n",
        ),
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();

    // Append the native turn_duration row while teardown is draining.
    let writer_path = path.clone();
    let writer = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let mut transcript = std::fs::OpenOptions::new().append(true).open(&writer_path).unwrap();
        writeln!(
            transcript,
            "{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"native-1\",\"durationMs\":77,\"timestamp\":\"2026-12-04T17:33:10.780Z\"}}"
        )
        .unwrap();
    });

    let runner = ScriptedTmuxRunner::new("tok-timing-drain", None);
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    writer.await.unwrap();
    assert_eq!(read_active_ms(db, &exec), Some(77));
    assert!(runner.recorded_escape_at().is_none());
    assert!(runner.recorded_kill_at().is_some());
}

#[tokio::test]
async fn stale_claude_null_stop_reason_skips_interrupt_and_reaps() {
    let (state, dir) = test_server_state();
    let db = state.work_db.as_ref();
    let product = create_product(db);
    let item = create_active_chore(db, &product, "stale null stop_reason");
    let exec = seed_tmux_run(db, &item, "boss-timing-stale", "tok-timing-stale", 4_194_303);
    db.record_execution_launch_config(&exec, "claude", "sonnet", None)
        .unwrap();
    let path = dir.path().join("claude.jsonl");
    let old_start = rfc3339_offset_ms(-10 * 60 * 1_000);
    let old_reply = rfc3339_offset_ms(-9 * 60 * 1_000);
    std::fs::write(
        &path,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "user",
                "uuid": "prompt",
                "timestamp": old_start,
                "message": {"role": "user", "content": "work"}
            }),
            serde_json::json!({
                "type": "assistant",
                "timestamp": old_reply,
                "message": {"id": "msg", "model": "sonnet", "stop_reason": null, "usage": {"input_tokens": 1, "output_tokens": 2}}
            }),
        ),
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    let runner = ScriptedTmuxRunner::new("tok-timing-stale", None);
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    assert!(runner.recorded_escape_at().is_none());
    assert!(runner.recorded_kill_at().is_some());
}

#[tokio::test(start_paused = true)]
async fn open_turn_interrupt_timeout_still_completes_reap() {
    let (state, dir) = test_server_state();
    let db = state.work_db.as_ref();
    let product = create_product(db);
    let item = create_active_chore(db, &product, "interrupt timeout completes reap");
    let exec = seed_tmux_run(db, &item, "boss-timing-timeout", "tok-timing-timeout", 4_194_303);
    db.record_execution_launch_config(&exec, "claude", "sonnet", None)
        .unwrap();
    let path = dir.path().join("claude.jsonl");
    let start_ts = rfc3339_offset_ms(-5_000);
    std::fs::write(
        &path,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "user",
                "uuid": "prompt",
                "timestamp": start_ts,
                "message": {"role": "user", "content": "work"}
            }),
            serde_json::json!({
                "type": "assistant",
                "message": {"id": "msg", "model": "sonnet", "stop_reason": "tool_use", "usage": {"input_tokens": 1, "output_tokens": 2}}
            }),
        ),
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    // Runner does not append a closing boundary on Escape, forcing the 8s timeout path.
    let runner = ScriptedTmuxRunner::new("tok-timing-timeout", None);
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    assert_eq!(read_active_ms(db, &exec), None);
    assert!(runner.recorded_escape_at().unwrap() < runner.recorded_kill_at().unwrap());
}

#[tokio::test]
async fn missing_transcript_with_open_turn_completes_reap_without_interrupt() {
    let (state, dir) = test_server_state();
    let db = state.work_db.as_ref();
    let product = create_product(db);
    let item = create_active_chore(db, &product, "missing transcript reap");
    let exec = seed_tmux_run(db, &item, "boss-timing-missing", "tok-timing-missing", 4_194_303);
    db.record_execution_launch_config(&exec, "claude", "sonnet", None)
        .unwrap();
    let path = dir.path().join("claude.jsonl");
    let start_ts = rfc3339_offset_ms(-5_000);
    std::fs::write(
        &path,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "user",
                "uuid": "prompt",
                "timestamp": start_ts,
                "message": {"role": "user", "content": "work"}
            }),
        ),
    )
    .unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    // Seed an open turn in RunCostCapture, then remove the transcript before teardown.
    state
        .run_cost_capture
        .capture_and_persist(db, &exec, &path, None)
        .await
        .unwrap();
    std::fs::remove_file(&path).unwrap();

    let runner = ScriptedTmuxRunner::new("tok-timing-missing", None);
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    assert!(runner.recorded_escape_at().is_none());
    assert!(runner.recorded_kill_at().is_some());
}
