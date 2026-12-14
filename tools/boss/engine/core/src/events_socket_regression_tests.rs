use super::tests::{db_with_started_execution, handle_payload};
use super::*;
use tempfile::TempDir;

#[tokio::test]
async fn agy_refusal_close_releases_the_live_call_before_idle_stop() {
    use crate::live_worker_state::{HookOrigin, LiveWorkerStateRegistry};
    let (_dir, db, run_id) = db_with_started_execution(Some("agy"));
    let drivers = DriverRegistry::default();
    let live = LiveWorkerStateRegistry::new();
    live.register_spawn(1, &run_id, "agy", 42, None);
    let denied_close = actual_agy_denied_close(&run_id).await;
    for conversation in ["parent", "child"] {
        for (name, id) in [
            ("SessionStart", ""),
            ("PreToolUse", "A"),
            ("PostToolUseFailure", "A"),
            ("PreToolUse", "B"),
            ("PostToolUse", "B"),
        ] {
            if conversation == "child" && name == "SessionStart" {
                continue;
            }
            let mut raw = serde_json::json!({
                "hookEventName": name, "conversationId": conversation, "_boss_run_id": run_id,
                "toolCall": {"id": id, "name": "run_command", "args": {"CommandLine": "true"}},
                "error": if name == "PostToolUseFailure" { "Boss guard denied execution" } else { "" },
            });
            if name == "PostToolUseFailure" {
                raw = denied_close.clone();
                raw["conversationId"] = serde_json::json!(conversation);
            }
            let incoming = handle_payload(&db, &drivers, &raw.to_string()).await.unwrap().unwrap();
            assert_eq!(incoming.connection.from_subagent, conversation == "child");
            live.apply_tool_hook_event(
                1,
                HookOrigin {
                    from_subagent: incoming.connection.from_subagent,
                    ..HookOrigin::default()
                },
                &incoming.event,
                incoming.tool_call_id.as_deref(),
                incoming.agent_id.as_deref(),
            );
        }
        assert!(live.get(1).unwrap().current_tool.is_none());
        assert_eq!(
            live.semantic_progress_for_slot(1).unwrap().tool_condition,
            crate::semantic_progress::SemanticToolCondition::Idle
        );
    }
}

async fn actual_agy_denied_close(run: &str) -> serde_json::Value {
    use crate::driver::{AgentDriver, PermissionInput, WorkerKind};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    let dir = TempDir::new().unwrap();
    let homes = dir.path().join("homes");
    let _env = boss_engine_driver::agy::test_environment::env_for_provision(&homes);
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let forwarder = dir.path().join("boss-event");
    let captured = dir.path().join("captured.jsonl");
    let path = serde_json::to_string(&captured).unwrap();
    std::fs::write(&forwarder, format!("#!/usr/bin/env python3\nimport os,sys\ndata=sys.stdin.buffer.read()+b'\\n'\nfd=os.open({path},os.O_WRONLY|os.O_CREAT|os.O_APPEND,0o600)\nos.write(fd,data)\nos.close(fd)\n")).unwrap();
    std::fs::set_permissions(&forwarder, std::fs::Permissions::from_mode(0o755)).unwrap();
    let driver = boss_engine_driver::agy::AgyDriver::default();
    driver.provision_workspace(&workspace, "fixture", run).await.unwrap();
    let input = PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(workspace)
        .events_socket_path(dir.path().join("boss-data/events.sock"))
        .boss_event_path(forwarder)
        .run_id(run)
        .lease_id("fixture")
        .execution_kind("task_implementation")
        .is_remote(false)
        .build();
    let artifacts = driver.write_permission_config(&input, dir.path()).await.unwrap();
    let hooks = artifacts
        .config_files
        .iter()
        .find(|path| path.file_name().is_some_and(|name| name == "hooks.json"))
        .unwrap();
    let hooks: serde_json::Value = serde_json::from_slice(&std::fs::read(hooks).unwrap()).unwrap();
    let command = hooks["boss"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
    let mut child = Command::new("/bin/sh")
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::json!({
                "hookEventName": "PreToolUse", "conversationId": "parent", "_boss_run_id": run,
                "toolCall": {"id": "A", "name": "run_command", "args": {"CommandLine": "open -a Boss"}},
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["decision"],
        "deny"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            for line in std::fs::read_to_string(&captured).unwrap_or_default().lines() {
                if let Ok(event) = serde_json::from_str::<serde_json::Value>(line)
                    && event["hookEventName"] == "PostToolUseFailure"
                {
                    return event;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn agy_tool_origin_tracks_claimed_parent() {
    let (_dir, db, run_id) = db_with_started_execution(Some("agy"));
    let registry = DriverRegistry::default();
    for (event, conversation, child) in [
        ("PreToolUse", "unclaimed", false),
        ("SessionStart", "parent", false),
        ("PreToolUse", "child", true),
        ("PreToolUse", "parent", false),
        ("PostToolUse", "child", true),
        ("PostToolUse", "parent", false),
    ] {
        let payload = serde_json::json!({
            "hookEventName": event, "conversationId": conversation,
            "toolCall": {"name": "run_command", "args": {"CommandLine": "true"}},
            "_boss_run_id": run_id,
        });
        let incoming = handle_payload(&db, &registry, &payload.to_string())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(incoming.connection.from_subagent, child, "{event} {conversation}");
    }
}

// The engine bounds a hook read with a real-time deadline, and how long a
// sender needs to push two megabytes through the socket depends on host load.
// Neither is what this test is about, so the clock is paused: it cannot
// advance while the blocking sender is still running, and the engine has to
// drain to the sender's half-close before it answers.
#[tokio::test(start_paused = true)]
async fn oversized_sender_finishes_writing_and_receives_permanent_rejection() {
    let (_dir, db, _) = db_with_started_execution(None);
    let registry = DriverRegistry::default();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("events.sock");
    let listener = bind_events_socket(&path).unwrap();
    let client = tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        let mut stream = std::os::unix::net::UnixStream::connect(path).unwrap();
        // Larger than both the read cap and the socket send buffer.
        stream.write_all(&vec![b'x'; 2 * 1024 * 1024]).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    });
    let (stream, _) = listener.accept().await.unwrap();
    assert!(matches!(
        handle_connection(stream, &registry, &db).await,
        Err(SocketError::PayloadTooLarge { .. })
    ));
    assert!(client.await.unwrap().starts_with(REJECTION_PREFIX));
}

#[tokio::test]
async fn local_shim_bounds_large_hook_and_heals_poisoned_buffer_before_stop() {
    let (_dir, db, run_id) = db_with_started_execution(Some("claude"));
    let registry = DriverRegistry::default();
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("events.sock");
    let listener = bind_events_socket(&path).unwrap();
    let buffer = workspace.path().join(".boss/events-pending.jsonl");
    std::fs::create_dir_all(buffer.parent().unwrap()).unwrap();
    let large = serde_json::json!({
        "hook_event_name": "PostToolUse", "session_id": "parent",
        "tool_name": "Write", "tool_input": {"content": "x".repeat(300 * 1024)},
        "tool_response": {},
    });
    // Simulate a record buffered by an older shim, which must be quarantined.
    std::fs::write(&buffer, format!("{large}\n")).unwrap();
    for payload in [
        large,
        serde_json::json!({
            "hook_event_name": "Stop", "session_id": "parent", "stop_hook_active": false,
        }),
    ] {
        let socket = path.clone();
        let workspace_path = workspace.path().to_owned();
        let run_id = run_id.clone();
        let is_stop = payload["hook_event_name"] == "Stop";
        let client = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            use std::process::{Command, Stdio};
            let mut child = Command::new(std::env::var("BOSS_TEST_EVENT_SHIM").unwrap())
                .env("BOSS_EVENTS_SOCKET", socket)
                .env("BOSS_WORKSPACE", workspace_path)
                .env("BOSS_RUN_ID", run_id)
                .env_remove("BOSS_EVENT_SPOOL")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.to_string().as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        });
        let (stream, _) = tokio::time::timeout(std::time::Duration::from_secs(20), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let incoming = handle_connection(stream, &registry, &db).await.unwrap().unwrap();
        assert_eq!(matches!(incoming.event, WorkerEvent::Stop { .. }), is_stop);
        client.await.unwrap();
        assert!(std::fs::read(&buffer).unwrap().is_empty());
    }
    let rejected = std::fs::read_to_string(workspace.path().join(".boss/events-rejected.jsonl")).unwrap();
    let record: serde_json::Value = serde_json::from_str(rejected.trim()).unwrap();
    assert_eq!(record["rejected_reason"], "hook exceeds ingress size limit");
}

fn incoming_stop(run_id: &str, transcript_path: Option<&str>) -> IncomingHookEvent {
    IncomingHookEvent::for_test(
        WorkerEvent::Stop {
            session_id: "s".to_owned(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
        Some(run_id.to_owned()),
        transcript_path.map(str::to_owned),
    )
}

fn write_transcript(dir: &TempDir, name: &str, lines: &[&str]) -> String {
    use std::io::Write;
    let path = dir.path().join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    for line in lines {
        writeln!(f, "{line}").unwrap();
    }
    path.to_string_lossy().into_owned()
}

const CODEX_API_ERROR_PROSE: &str = r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"API Error handling is now fixed"}]}}"#;
const GROK_API_ERROR_PROSE: &str = r#"{"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"API Error handling is now fixed"}}}}"#;
const AGY_API_ERROR_PROSE: &str = r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"API Error handling is now fixed"}"#;
const AGY_QUOTA_ROW: &str = r#"{"step_index":7,"source":"MODEL","type":"ERROR_MESSAGE","status":"ERROR","error":"You have exhausted your quota on this model."}"#;
const AGY_TOOL_CALL_ROW: &str = r#"{"step_index":8,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo recovered"}}]}"#;
const AGY_TOOL_RESULT_ROW: &str = r#"{"step_index":9,"source":"MODEL","type":"GENERIC","status":"DONE","content":"Command exited with code 0.\n\nCommand output:\nrecovered"}"#;

async fn assert_stop_publishes_no_idle(db: &WorkDb, run_id: &str, transcript: &str) {
    let bus = EventBus::new();
    let mut sub = bus.subscribe(boss_event_bus::TopicFilter::all());
    publish_hook_derived_events(&bus, db, &incoming_stop(run_id, Some(transcript))).await;
    bus.publish(Event::DispatchReady);
    let event = sub.recv().await.expect("sentinel event");
    assert_eq!(
        event,
        Event::DispatchReady,
        "no TransientErrorIdle should have been published"
    );
}

#[tokio::test]
async fn native_codex_api_error_prose_does_not_publish_idle_error() {
    let (dir, db, run_id) = db_with_started_execution(Some("codex"));
    let transcript = write_transcript(&dir, "t.jsonl", &[CODEX_API_ERROR_PROSE]);
    assert_stop_publishes_no_idle(&db, &run_id, &transcript).await;
}

#[tokio::test]
async fn native_grok_api_error_prose_does_not_publish_idle_error() {
    let (dir, db, run_id) = db_with_started_execution(Some("grok"));
    let transcript = write_transcript(&dir, "t.jsonl", &[GROK_API_ERROR_PROSE]);
    assert_stop_publishes_no_idle(&db, &run_id, &transcript).await;
}

#[tokio::test]
async fn native_agy_api_error_prose_does_not_publish_idle_error() {
    let (dir, db, run_id) = db_with_started_execution(Some("agy"));
    let transcript = write_transcript(&dir, "t.jsonl", &[AGY_API_ERROR_PROSE]);
    assert_stop_publishes_no_idle(&db, &run_id, &transcript).await;
}

#[tokio::test]
async fn raw_agy_quota_then_tool_progress_does_not_publish_idle_error() {
    let (dir, db, run_id) = db_with_started_execution(Some("agy"));
    let transcript = write_transcript(
        &dir,
        "t.jsonl",
        &[AGY_QUOTA_ROW, AGY_TOOL_CALL_ROW, AGY_TOOL_RESULT_ROW],
    );
    assert_stop_publishes_no_idle(&db, &run_id, &transcript).await;
}

#[tokio::test]
async fn grok_parallel_hook_ids_reach_the_reducer_and_prevent_a_false_hang() {
    use crate::hung_worker::{HungSignals, hung_since};
    use crate::live_worker_state::{HookOrigin, LiveWorkerStateRegistry};
    let (_dir, db, run_id) = db_with_started_execution(Some("grok"));
    let drivers = DriverRegistry::default();
    let live = LiveWorkerStateRegistry::new();
    live.register_spawn(1, &run_id, "grok", 42, None);
    for (kind, name, id) in [
        ("pre_tool_use", "todo_write", "A"),
        ("pre_tool_use", "run_terminal_command", "B"),
        ("post_tool_use", "todo_write", "A"),
    ] {
        let raw = serde_json::json!({"hookEventName": kind, "sessionId": "parent",
            "toolName": name, "toolUseId": id, "toolInput": {}, "toolResult": {}, "_boss_run_id": run_id});
        let incoming = handle_payload(&db, &drivers, &raw.to_string()).await.unwrap().unwrap();
        assert_eq!(incoming.tool_call_id.as_deref(), Some(id));
        live.apply_tool_hook_event(
            1,
            HookOrigin {
                observed_at_ms: Some(1000),
                ..HookOrigin::default()
            },
            &incoming.event,
            incoming.tool_call_id.as_deref(),
            incoming.agent_id.as_deref(),
        );
    }
    let state = live.get(1).unwrap();
    assert_eq!(state.current_tool.as_deref(), Some("Bash"));
    assert!(
        hung_since(
            &state,
            live.semantic_progress_for_slot(1).as_ref(),
            crate::driver::ProgressFidelity::Rich,
            HungSignals::default(),
            100_000
        )
        .is_none()
    );
    live.apply_tool_hook_event(
        1,
        HookOrigin {
            observed_at_ms: Some(1000),
            ..HookOrigin::default()
        },
        &boss_protocol::WorkerEvent::PostToolUse {
            session_id: "parent".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
            tool_response: serde_json::json!({}),
        },
        Some("B"),
        None,
    );
    assert!(
        hung_since(
            &live.get(1).unwrap(),
            live.semantic_progress_for_slot(1).as_ref(),
            crate::driver::ProgressFidelity::Rich,
            HungSignals::default(),
            100_000
        )
        .is_some()
    );
}

#[tokio::test]
async fn guard_denial_forwards_a_terminal_call_through_the_real_shim() {
    let (_dir, db, run) = db_with_started_execution(Some("claude"));
    let registry = DriverRegistry::default();
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("guard.sock");
    let listener = bind_events_socket(&path).unwrap();
    let config = boss_engine_driver::ProgressObservationConfig {
        events_socket_path: path,
        lease_id: "fixture".into(),
        run_id: run.clone(),
        workspace_path: workspace.path().into(),
        forwarder_binary: std::env::var("BOSS_TEST_EVENT_SHIM").unwrap().into(),
    };
    let command =
        boss_engine_driver::guard_with_call_completion(boss_engine_driver::claude::BOSS_LAUNCH_GUARD_COMMAND, &config);
    assert!(command.len() < 128 * 1024, "guard must fit Linux's per-argument limit");
    let client = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/sh")
            .args(["-c", &command])
            .env_remove("BOSS_EVENT_SPOOL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                serde_json::json!({
                    "hook_event_name": "PreToolUse", "session_id": "session", "tool_use_id": "denied-call",
                    "tool_name": "Bash", "tool_input": {"command": "open -a Boss"}
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        child.wait_with_output().unwrap()
    });
    let (stream, _) = tokio::time::timeout(std::time::Duration::from_secs(30), listener.accept())
        .await
        .expect("detached close event did not connect")
        .unwrap();
    let incoming = handle_connection(stream, &registry, &db).await.unwrap().unwrap();
    assert_eq!(incoming.run_id.as_deref(), Some(run.as_str()));
    assert_eq!(incoming.tool_call_id.as_deref(), Some("denied-call"));
    assert!(matches!(incoming.event, WorkerEvent::PostToolUse { ref session_id, .. } if session_id == "session"));
    let result = client.await.unwrap();
    assert!(result.status.success());
    let decision: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(decision["decision"], "block");
}

#[tokio::test]
async fn guard_denial_returns_before_an_unreachable_events_socket_connects() {
    let (_dir, _db, run) = db_with_started_execution(Some("claude"));
    let workspace = TempDir::new().unwrap();
    let config = boss_engine_driver::ProgressObservationConfig {
        events_socket_path: workspace.path().join("missing.sock"),
        lease_id: "fixture".into(),
        run_id: run,
        workspace_path: workspace.path().into(),
        forwarder_binary: std::env::var("BOSS_TEST_EVENT_SHIM").unwrap().into(),
    };
    let command =
        boss_engine_driver::guard_with_call_completion(boss_engine_driver::claude::BOSS_LAUNCH_GUARD_COMMAND, &config);
    assert!(
        command.contains("BOSS_RUN_ID="),
        "plaintext run identity must remain visible to leaked-hook detectors"
    );
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/sh")
            .args(["-c", &command])
            .env_remove("BOSS_EVENT_SPOOL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                serde_json::json!({
                    "hook_event_name": "PreToolUse", "session_id": "session", "tool_use_id": "denied-call",
                    "tool_name": "Bash", "tool_input": {"command": "open -a Boss"}
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "deny must not wait on events-socket connect retries: {:?}",
        started.elapsed()
    );
    assert!(result.status.success());
    let decision: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(decision["decision"], "block");
}
