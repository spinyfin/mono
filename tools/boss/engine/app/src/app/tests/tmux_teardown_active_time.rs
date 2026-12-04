use super::*;
use boss_tmux::Tmux;
use std::io::Write;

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
    std::fs::write(&path, concat!(
        "{\"type\":\"event_msg\",\"timestamp\":\"2026-12-04T10:00:00Z\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn\"}}\n",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":1,\"output_tokens\":2}}}}\n",
    )).unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    let runner = ScriptedGrokTmuxRunner::new(
        "tok-codex-timing",
        Some(Box::new(move || {
            let mut transcript = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                transcript,
                "{}",
                serde_json::json!({
                    "type":"event_msg", "timestamp":"2026-12-04T10:00:02.500Z",
                    "payload":{"type":"turn_aborted","turn_id":"turn","duration_ms":2501}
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
    let active: Option<i64> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT agent_active_ms FROM work_runs WHERE execution_id = ?1",
            [&exec],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, Some(2501));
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
    std::fs::write(&path, concat!(
        "{\"type\":\"user\",\"uuid\":\"prompt\",\"timestamp\":\"2026-12-04T10:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"work\"}}\n",
        "{\"type\":\"assistant\",\"message\":{\"id\":\"msg\",\"model\":\"sonnet\",\"stop_reason\":\"tool_use\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n",
    )).unwrap();
    db.set_run_transcript_path_if_unset(&exec, path.to_str().unwrap())
        .unwrap();
    let runner = ScriptedGrokTmuxRunner::new(
        "tok-timing",
        Some(Box::new(move || {
            let mut transcript = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(transcript, "{}", serde_json::json!({
            "type":"user", "uuid":"interrupted", "timestamp":"2026-12-04T10:00:02.500Z",
            "message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}
        })).unwrap();
        })),
    );
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    let active: Option<i64> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT agent_active_ms FROM work_runs WHERE execution_id = ?1",
            [&exec],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, Some(2500));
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
    let runner = ScriptedGrokTmuxRunner::dead_pane("tok-timing-dead");
    let tmux = Tmux::with_runner_and_socket("/test/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let identity = read_back_identity(db, &exec);
    assert_eq!(
        state.reap_tmux_worker_with(&tmux, &exec, &identity).await,
        TmuxTeardownOutcome::Reaped
    );
    let active: Option<i64> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT agent_active_ms FROM work_runs WHERE execution_id = ?1",
            [&exec],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, Some(1234));
    assert!(runner.recorded_escape_at().is_none());
}
