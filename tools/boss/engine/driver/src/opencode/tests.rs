use super::*;
use boss_acp_client::journal::{Direction, WireRecord};
use serde_json::json;

fn record(dir: Direction, line: Value) -> Value {
    serde_json::to_value(WireRecord {
        seq: 1,
        ts_ms: 1000,
        dir,
        line: line.to_string(),
        invalid: None,
    })
    .unwrap()
}

fn start(session: &mut dyn ProgressSessionNormalizer) {
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
        ))
        .unwrap();
    assert!(matches!(
        session
            .normalize_progress_events(&record(
                Direction::FromAgent,
                json!({"id": 1, "result": {"sessionId": "root"}})
            ))
            .unwrap()[0],
        WorkerEvent::SessionStart { .. }
    ));
}

#[test]
fn journal_resume_keeps_command_input_and_cancel_correlation() {
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    start(&mut session);
    session.normalize_progress_events(&record(Direction::ToAgent, json!({"id": 2, "method": "session/prompt", "params": {"sessionId": "root", "prompt": [{"type": "text", "text": "do work"}]}}))).unwrap();
    session.normalize_progress_events(&record(Direction::FromAgent, json!({"method": "session/update", "params": {"sessionId": "root", "update": {
        "sessionUpdate": "tool_call", "toolCallId": "call", "title": "bash", "status": "in_progress", "rawInput": {"command": "bazel test //..."}
    }}}))).unwrap();
    let snapshot = session.resume_state().unwrap();
    let mut resumed = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    resumed.restore_resume_state(&snapshot).unwrap();
    let events = resumed.normalize_progress_events(&record(Direction::FromAgent, json!({"method": "session/update", "params": {"sessionId": "root", "update": {
        "sessionUpdate": "tool_call_update", "toolCallId": "call", "status": "completed", "rawOutput": {"output": "truncated output", "metadata": {"exit": 7, "truncated": true}}
    }}}))).unwrap();
    match &events[0] {
        WorkerEvent::PostToolUse {
            tool_name,
            tool_input,
            tool_response,
            ..
        } => {
            assert_eq!(tool_name, "Bash");
            assert_eq!(tool_input["command"], "bazel test //...");
            assert_eq!(tool_response["exit_code"], 7);
        }
        other => panic!("expected command result: {other:?}"),
    }
    let stop = record(
        Direction::FromAgent,
        json!({"id": 2, "result": {"stopReason": "cancelled"}}),
    );
    assert!(matches!(
        resumed.normalize_progress_events(&stop).unwrap()[0],
        WorkerEvent::Stop {
            stop_reason: boss_protocol::StopReason::Interrupted,
            ..
        }
    ));
    assert!(resumed.normalize_progress_events(&stop).unwrap().is_empty());
}

#[test]
fn child_activity_cannot_end_or_replace_the_root_session() {
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    start(&mut session);
    let event = record(
        Direction::FromAgent,
        json!({"method": "session/update", "params": {"sessionId": "child", "update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "child progress"}}}}),
    );
    assert!(
        matches!(&session.normalize_progress_events(&event).unwrap()[0], WorkerEvent::ModelProgress { session_id } if session_id == "root")
    );
    assert!(session.last_event_from_subagent());
    assert!(
        session
            .normalize_progress_events(&record(
                Direction::FromAgent,
                json!({"id": 50, "result": {"stopReason": "end_turn"}})
            ))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn switch_changes_launch_and_capabilities_but_keeps_recorded_harnesses() {
    let _switch = test_support::bedrock_opencode_override(true);
    let registry = DriverRegistry::default();
    let launching = registry.require("bedrock").unwrap();
    let state = DriverRuntimeState::new(json!({"harness": HARNESS_OPENCODE}));
    let legacy = DriverRuntimeState::new(json!({"codex_home": "/old/home"}));
    assert!(launching.capabilities().provides(Capability::CommandOutcomeObservation));
    set_bedrock_opencode_acp_enabled(false);
    assert_eq!(registry.require("bedrock").unwrap().descriptor().harness, HARNESS_CODEX);
    assert!(
        !registry
            .require("bedrock")
            .unwrap()
            .capabilities()
            .provides(Capability::CommandOutcomeObservation)
    );
    assert_eq!(
        registry
            .require_for_runtime_state("bedrock", Some(&state))
            .unwrap()
            .stop(),
        StopDelivery::AcpClose
    );
    assert_eq!(
        registry
            .require_for_runtime_state("bedrock", Some(&legacy))
            .unwrap()
            .descriptor()
            .harness,
        HARNESS_CODEX
    );
    assert_eq!(launching.probe(), ProbeDelivery::AcpPrompt);
    set_bedrock_opencode_acp_enabled(true);
    assert_eq!(
        registry.require("bedrock").unwrap().descriptor().harness,
        HARNESS_OPENCODE
    );
}

#[test]
fn ambiguous_acp_api_error_does_not_claim_expired_credentials() {
    assert_eq!(
        classify_provider_error("Internal error: undefined: APIError"),
        WorkerErrorClass::Indeterminate
    );
    assert_eq!(
        classify_provider_error("ThrottlingException 429"),
        WorkerErrorClass::Transient
    );
}

#[test]
fn private_provisioning_guards_and_teardown_preserve_the_durable_journal() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("host");
    std::fs::create_dir_all(&host_home).unwrap();
    let _host = test_support::home_override(&host_home);
    let _homes = test_support::opencode_homes_override(&tmp.path().join("homes"));
    let _store = test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let home = home::home_for_run("private-run").unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let state = home::provision_in(&home, &workspace, "private-run", "FAKE_TEST_TOKEN").unwrap();
    assert_eq!(state.to_driver_runtime_state().as_value()["harness"], HARNESS_OPENCODE);
    let config_path = home.join("xdg/config/opencode/opencode.json");
    let config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(config["model"], config["small_model"]);
    assert_eq!(config["permission"]["task"], "allow");
    assert_eq!(
        config["provider"]["amazon-bedrock"]["models"][config::MODEL]["limit"]["context"],
        1_048_568
    );
    assert_eq!(
        config["provider"]["amazon-bedrock"]["models"][config::MODEL]["limit"]["output"],
        128_000
    );
    assert_eq!(
        std::fs::metadata(home.join("bedrock-token"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(config_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o222,
        0
    );
    let directives = config::environment(&home).unwrap();
    assert!(!format!("{directives:?}").contains("FAKE_TEST_TOKEN"));
    assert!(
        !directives
            .iter()
            .any(|e| matches!(e, EnvDirective::Set(k, _) if k == "OPENCODE_PURE"))
    );
    let path_guard = tmp.path().join("path-guard.py");
    std::fs::write(&path_guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let input = PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(workspace.clone())
        .events_socket_path(tmp.path().join("engine/events.sock"))
        .boss_event_path(tmp.path().join("boss-event"))
        .run_id("private-run")
        .lease_id("lease")
        .execution_kind("task_implementation")
        .is_remote(false)
        .path_guard_script(path_guard)
        .build();
    config::permissions(&input).unwrap();
    let guards: Vec<Value> = serde_json::from_slice(&std::fs::read(home.join("guards.json")).unwrap()).unwrap();
    for (command, denied) in [
        ("pwd".to_owned(), false),
        ("sudo true".into(), true),
        ("jj git push".into(), true),
        ("bash -lc 'jj git push'".into(), true),
        ("sh -c 'gh pr create'".into(), true),
        ("env rm -rf /tmp/example".into(), true),
        ("bossctl state".into(), true),
        ("bash -lc 'sudo true'".into(), true),
        (
            format!(
                "cat {}",
                boss_ssh_transport::shell_quote(&home.join("bedrock-token").display().to_string())
            ),
            true,
        ),
    ] {
        let payload = json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": workspace});
        let blocked = guards.iter().any(|guard| guard_denies(guard, &payload, &workspace));
        assert_eq!(blocked, denied, "{command}");
    }
    let journal = "{\"durable\":true}\n";
    std::fs::write(&state.journal_path, journal).unwrap();
    let _switch = test_support::bedrock_opencode_override(false);
    let driver = DriverRegistry::default()
        .require_for_runtime_state("bedrock", Some(&state.to_driver_runtime_state()))
        .unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(driver.teardown_workspace(None, "private-run", Some(&state.to_driver_runtime_state())))
        .unwrap();
    assert!(!home.join("bedrock-token").exists());
    home::reclaim(&home).unwrap();
    assert!(!home.exists());
    assert_eq!(std::fs::read_to_string(state.journal_path).unwrap(), journal);
    assert!(home::assert_safe_to_delete(&home::homes_root()).is_err());
}

fn guard_denies(guard: &Value, payload: &Value, workspace: &Path) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    writer.write_all(payload.to_string().as_bytes()).unwrap();
    drop(writer);
    let fd: std::os::fd::OwnedFd = reader.into();
    let argv = guard["argv"].as_array().unwrap();
    let output = Command::new(argv[0].as_str().unwrap())
        .args(argv[1..].iter().map(|v| v.as_str().unwrap()))
        .current_dir(workspace)
        .stdin(Stdio::from(fd))
        .output()
        .unwrap();
    if !output.status.success() {
        eprintln!(
            "guard failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return true;
    }
    let response: Value = serde_json::from_slice(&output.stdout).expect("guard must emit JSON");
    let denied = matches!(response["decision"].as_str(), Some("deny" | "block" | "ask"));
    if denied {
        eprintln!("guard denied: {response}");
    }
    denied
}

#[test]
fn transcript_reader_handles_acp_and_codex_without_a_live_flag_store() {
    let _switch = test_support::bedrock_opencode_override(false);
    let driver = DriverRegistry::default().require_for_transcript("bedrock").unwrap();
    let mut transcript = driver.transcript_session().unwrap();
    let prompt = record(
        Direction::ToAgent,
        json!({"method": "session/prompt", "params": {"prompt": [{"type": "text", "text": "hello"}]}}),
    );
    assert_eq!(
        transcript.normalize_transcript_entry(prompt)["content"][0]["text"],
        "hello"
    );
    let legacy = json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "legacy response"}]}});
    assert_eq!(
        transcript.normalize_transcript_entry(legacy.clone()),
        CodexDriver::default().normalize_transcript_entry(legacy)
    );
}
