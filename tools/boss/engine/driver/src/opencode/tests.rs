use super::*;
use boss_acp_client::journal::{Direction, WireRecord};
use boss_protocol::SessionStartSource;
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
fn session_start_leaves_the_model_to_launch_data() {
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
        ))
        .unwrap();
    let events = session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({"id": 1, "result": {"sessionId": "root"}}),
        ))
        .unwrap();
    assert!(matches!(&events[0], WorkerEvent::SessionStart { model: None, .. }));
}

#[test]
fn session_new_config_options_confirm_the_observed_model() {
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
        ))
        .unwrap();
    let events = session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({
                "id": 1,
                "result": {
                    "sessionId": "root",
                    "configOptions": [{"id": "model", "currentValue": "amazon/ergo-1.0"}]
                }
            }),
        ))
        .unwrap();
    match &events[0] {
        WorkerEvent::SessionStart { model, source, .. } => {
            assert_eq!(model.as_deref(), Some("amazon/ergo-1.0"));
            assert_eq!(*source, SessionStartSource::Startup);
        }
        other => panic!("expected SessionStart, got {other:?}"),
    }
}

#[test]
fn set_config_option_and_usage_jsonl_update_the_observed_model() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("acp-journal.jsonl");
    let usage = dir.path().join("usage.jsonl");
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig {
        transcript_path: Some(journal),
        ..ProgressSessionConfig::default()
    });
    start(&mut session);
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 9, "method": "session/set_config_option", "params": {"sessionId": "root"}}),
        ))
        .unwrap();
    let events = session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({
                "id": 9,
                "result": {"configOptions": [{"id": "model", "currentValue": "amazon/ergo-1.0"}]}
            }),
        ))
        .unwrap();
    match &events[0] {
        WorkerEvent::SessionStart { model, source, .. } => {
            assert_eq!(model.as_deref(), Some("amazon/ergo-1.0"));
            assert_eq!(*source, SessionStartSource::Resume);
        }
        other => panic!("expected SessionStart, got {other:?}"),
    }

    let mut usage_log = format!(
        "{}\n",
        json!({
            "session_id": "root",
            "model": "global.amazon.ergo-1.0",
            "is_subagent": false,
            "is_compaction": false,
        })
    );
    std::fs::write(&usage, &usage_log).unwrap();
    let events = session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "root",
                    "update": {"sessionUpdate": "agent_message_chunk"}
                }
            }),
        ))
        .unwrap();
    match events
        .iter()
        .find(|event| matches!(event, WorkerEvent::SessionStart { .. }))
    {
        Some(WorkerEvent::SessionStart { model, source, .. }) => {
            assert_eq!(model.as_deref(), Some("global.amazon.ergo-1.0"));
            assert_eq!(*source, SessionStartSource::Resume);
        }
        other => panic!("expected SessionStart, got {other:?}"),
    }

    usage_log.push_str(&format!(
        "{}\n",
        json!({
            "session_id": "root",
            "model": "compaction-model",
            "is_subagent": false,
            "is_compaction": true,
        })
    ));
    std::fs::write(&usage, &usage_log).unwrap();
    let events = session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "root",
                    "update": {"sessionUpdate": "agent_thought_chunk"}
                }
            }),
        ))
        .unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::SessionStart { .. }))
    );

    let err = session.normalize_progress_events(&json!({
        "session_id": "root",
        "model": "direct-sidecar-rejected",
        "is_subagent": false,
        "is_compaction": false,
    }));
    assert!(err.is_err(), "bare usage records must not be accepted directly");
}

#[test]
fn restored_journal_reconfirms_the_stored_model_once() {
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
        ))
        .unwrap();
    session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({
                "id": 1,
                "result": {
                    "sessionId": "root",
                    "configOptions": [{"id": "model", "currentValue": "amazon/ergo-1.0"}]
                }
            }),
        ))
        .unwrap();
    let snapshot = session.resume_state().unwrap();
    let mut resumed = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    resumed.restore_resume_state(&snapshot).unwrap();
    let events = resumed
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 2, "method": "session/prompt", "params": {"sessionId": "root", "prompt": []}}),
        ))
        .unwrap();
    match events
        .iter()
        .find(|event| matches!(event, WorkerEvent::SessionStart { .. }))
    {
        Some(WorkerEvent::SessionStart { model, source, .. }) => {
            assert_eq!(model.as_deref(), Some("amazon/ergo-1.0"));
            assert_eq!(*source, SessionStartSource::Resume);
        }
        other => panic!("expected restored SessionStart, got {other:?}"),
    }
    let later = resumed
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({"method": "session/update", "params": {"sessionId": "root", "update": {"sessionUpdate": "agent_message_chunk"}}}),
        ))
        .unwrap();
    assert!(
        later
            .iter()
            .all(|event| !matches!(event, WorkerEvent::SessionStart { .. })),
        "restored model must not re-emit on every later event"
    );
}

#[test]
fn set_config_option_request_value_confirms_when_result_omits_config_options() {
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    start(&mut session);
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({
                "id": 9,
                "method": "session/set_config_option",
                "params": {"sessionId": "root", "configId": "model", "value": "amazon/ergo-1.0"}
            }),
        ))
        .unwrap();
    let events = session
        .normalize_progress_events(&record(Direction::FromAgent, json!({"id": 9, "result": {}})))
        .unwrap();
    match &events[0] {
        WorkerEvent::SessionStart { model, source, .. } => {
            assert_eq!(model.as_deref(), Some("amazon/ergo-1.0"));
            assert_eq!(*source, SessionStartSource::Resume);
        }
        other => panic!("expected SessionStart, got {other:?}"),
    }
}

#[test]
fn rejected_set_config_option_leaves_the_observed_model_unchanged() {
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig::default());
    start(&mut session);
    let request = |id: u64, value: &str| {
        record(
            Direction::ToAgent,
            json!({
                "id": id,
                "method": "session/set_config_option",
                "params": {"sessionId": "root", "configId": "model", "value": value}
            }),
        )
    };
    let success = |id: u64| record(Direction::FromAgent, json!({"id": id, "result": {}}));
    session
        .normalize_progress_events(&request(9, "amazon/ergo-1.0"))
        .unwrap();
    assert_eq!(session.normalize_progress_events(&success(9)).unwrap().len(), 1);

    session
        .normalize_progress_events(&request(10, "rejected-model"))
        .unwrap();
    let events = session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({"id": 10, "error": {"code": -32602, "message": "unknown model"}}),
        ))
        .unwrap();
    assert!(events.is_empty(), "{events:?}");

    // The confirmed model is still the earlier one, so confirming it again is not news.
    session
        .normalize_progress_events(&request(11, "amazon/ergo-1.0"))
        .unwrap();
    assert!(session.normalize_progress_events(&success(11)).unwrap().is_empty());
}

#[test]
fn session_new_drains_sibling_usage_jsonl() {
    let dir = tempfile::TempDir::new().unwrap();
    let journal = dir.path().join("acp-journal.jsonl");
    std::fs::write(&journal, "").unwrap();
    std::fs::write(
        dir.path().join("usage.jsonl"),
        "{\"session_id\":\"root\",\"model\":\"amazon/ergo-1.0\",\"is_subagent\":false,\"is_compaction\":false}\n",
    )
    .unwrap();
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig {
        transcript_path: Some(journal),
        ..ProgressSessionConfig::default()
    });
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
        ))
        .unwrap();
    let events = session
        .normalize_progress_events(&record(
            Direction::FromAgent,
            json!({"id": 1, "result": {"sessionId": "root"}}),
        ))
        .unwrap();
    let confirmed = events.iter().find_map(|event| match event {
        WorkerEvent::SessionStart { model: Some(model), .. } => Some(model.as_str()),
        _ => None,
    });
    assert_eq!(confirmed, Some("amazon/ergo-1.0"));
}

#[test]
fn usage_sidecar_is_not_consumed_before_the_root_session_exists() {
    let dir = tempfile::TempDir::new().unwrap();
    let journal = dir.path().join("acp-journal.jsonl");
    std::fs::write(&journal, "").unwrap();
    std::fs::write(
        dir.path().join("usage.jsonl"),
        "{\"session_id\":\"root\",\"model\":\"amazon/ergo-1.0\",\"is_subagent\":false,\"is_compaction\":false}\n",
    )
    .unwrap();
    let mut session = progress::OpencodeProgress::new(&ProgressSessionConfig {
        transcript_path: Some(journal),
        ..ProgressSessionConfig::default()
    });
    session
        .normalize_progress_events(&record(
            Direction::ToAgent,
            json!({"id": 1, "method": "session/new", "params": {"cwd": "/workspace"}}),
        ))
        .unwrap();
    let before_handshake = session.resume_state().unwrap();
    assert_eq!(
        before_handshake
            .get("usage_bytes")
            .and_then(|value| value.as_u64())
            .unwrap_or(0),
        0,
        "usage.jsonl must wait for session/new before any byte is consumed"
    );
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
fn launch_is_opencode_and_legacy_codex_bedrock_rows_still_resolve() {
    let registry = DriverRegistry::default();
    let launching = registry.require("bedrock").unwrap();
    assert_eq!(launching.descriptor().harness, HARNESS_OPENCODE);
    assert!(launching.capabilities().provides(Capability::CommandOutcomeObservation));
    assert_eq!(launching.probe(), ProbeDelivery::AcpPrompt);
    let state = DriverRuntimeState::new(json!({"harness": HARNESS_OPENCODE}));
    assert_eq!(
        registry
            .require_for_runtime_state("bedrock", Some(&state))
            .unwrap()
            .stop(),
        StopDelivery::AcpClose
    );
    let legacy = DriverRuntimeState::new(json!({"codex_home": "/old/home"}));
    assert_eq!(
        registry
            .require_for_runtime_state("bedrock", Some(&legacy))
            .unwrap()
            .descriptor()
            .harness,
        HARNESS_OPENCODE
    );
    let unknown = DriverRuntimeState::new(json!({"harness": "unregistered"}));
    assert!(registry.require_for_runtime_state("bedrock", Some(&unknown)).is_err());
}

#[test]
fn teardown_removes_legacy_codex_bedrock_token_and_keeps_the_home() {
    let tmp = tempfile::tempdir().unwrap();
    let _homes = test_support::codex_homes_override(&tmp.path().join("homes"));
    let _transcripts = test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let run_id = "legacy-bedrock";
    let home = crate::codex::codex_home_for_run(run_id).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let token = home.join("bedrock-token");
    std::fs::write(&token, "secret").unwrap();
    std::fs::write(home.join("config.toml"), "retained").unwrap();
    let state = DriverRuntimeState::new(json!({
        "codex_home": home, "auth_source_path": "", "auth_fingerprint": "", "auth_policy": ""
    }));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(OpencodeBedrockDriver::default().teardown_workspace(None, run_id, Some(&state)))
        .unwrap();
    assert!(!token.exists(), "teardown must remove the bearer token");
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        "retained",
        "retain the rest of the home"
    );
}

#[test]
fn reentered_provision_reclaims_an_unstarted_home_and_refuses_a_live_host() {
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("host");
    let token_dir = host_home.join("Library/Application Support/Boss");
    std::fs::create_dir_all(&token_dir).unwrap();
    std::fs::write(token_dir.join("bedrock-bearer-token"), "FAKE_TEST_TOKEN\n").unwrap();
    let _host = test_support::home_override(&host_home);
    let _homes = test_support::opencode_homes_override(&tmp.path().join("homes"));
    let _store = test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    // Engine provisions, then dies before the worker host starts.
    let first = home::provision(&workspace, "resume-run").unwrap();
    let journal = "{\"durable\":true}\n";
    std::fs::write(&first.journal_path, journal).unwrap();

    // Startup recovery re-enters spawn for the same execution.
    let second = home::provision(&workspace, "resume-run").unwrap();
    assert_eq!(second.opencode_home, first.opencode_home);
    assert_eq!(std::fs::read_to_string(&second.journal_path).unwrap(), journal);

    // A live ACP host must never be replaced.
    let listener = UnixListener::bind(&second.socket_path).unwrap();
    let err = home::provision(&workspace, "resume-run").unwrap_err();
    assert!(format!("{err:#}").contains("live"), "{err:#}");
    drop(listener);

    // A confirmed-stopped host leaves a stale socket; reclaim and reprovision.
    let third = home::provision(&workspace, "resume-run").unwrap();
    assert_eq!(std::fs::read_to_string(&third.journal_path).unwrap(), journal);
    home::reclaim(&third.opencode_home).unwrap();
}

#[test]
fn opencode_xdg_config_receives_shared_jj_delegates() {
    fn run_jj(
        jj: &std::path::Path,
        args: &[&str],
        home: &std::path::Path,
        xdg: Option<&std::path::Path>,
    ) -> std::process::Output {
        let mut command = std::process::Command::new(jj);
        command
            .args(["--no-pager", "--color=never"])
            .args(args)
            .env("HOME", home)
            .env_remove("JJ_CONFIG");
        match xdg {
            Some(xdg) => {
                command.env("XDG_CONFIG_HOME", xdg);
            }
            None => {
                command.env_remove("XDG_CONFIG_HOME");
            }
        }
        command.output().unwrap()
    }

    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("host");
    let host_jj = host_home.join(".config/jj");
    std::fs::create_dir_all(&host_jj).unwrap();
    std::fs::write(
        host_jj.join("config.toml"),
        "[user]\nname = \"Host User\"\nemail = \"host@example.test\"\n",
    )
    .unwrap();
    let _host = test_support::home_override(&host_home);
    let _homes = test_support::opencode_homes_override(&tmp.path().join("homes"));
    let _store = test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workspace_arg = workspace.display().to_string();

    // Seed per-repository config through the host's jj before provisioning.
    let jj = std::env::var_os("BOSS_JJ_BIN")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    if let Some(jj) = &jj {
        let output = run_jj(jj, &["git", "init", &workspace_arg], &host_home, None);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let output = run_jj(
            jj,
            &[
                "-R",
                &workspace_arg,
                "config",
                "set",
                "--repo",
                "boss.verify",
                "\"repo-value\"",
            ],
            &host_home,
            None,
        );
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    let token_dir = host_home.join("Library/Application Support/Boss");
    std::fs::create_dir_all(&token_dir).unwrap();
    std::fs::write(token_dir.join("bedrock-bearer-token"), "FAKE_TEST_TOKEN\n").unwrap();
    let state = home::provision(&workspace, "xdg-run").unwrap();
    let home = state.opencode_home.clone();

    let host_repos = host_jj.join("repos");
    assert_eq!(
        std::fs::read_link(home.join("home/.config/jj/config.toml")).unwrap(),
        host_jj.join("config.toml")
    );
    // jj 0.36+ reads user and repo config from XDG_CONFIG_HOME, which opencode
    // points at <run>/xdg/config. Both delegates must live there.
    assert_eq!(
        std::fs::read_link(home.join("xdg/config/jj/config.toml")).unwrap(),
        host_jj.join("config.toml")
    );
    assert_eq!(
        std::fs::read_link(home.join("xdg/config/jj/repos")).unwrap(),
        host_repos
    );
    std::fs::create_dir_all(home.join("xdg/config/jj/repos/repo-id")).unwrap();
    assert!(host_repos.join("repo-id").is_dir());

    // Resolve config exactly as an opencode tool shell does. Modern jj keeps
    // repository config beside the XDG user config, so this must go through
    // the delegate; JJ_CONFIG alone does not relocate repository config.
    if let Some(jj) = &jj {
        let version = std::process::Command::new(jj).arg("--version").output().unwrap();
        let version = String::from_utf8_lossy(&version.stdout);
        let mut parts = version.split_whitespace().nth(1).unwrap_or_default().split('.');
        let major = parts.next().and_then(|part| part.parse::<u64>().ok());
        let minor = parts.next().and_then(|part| part.parse::<u64>().ok());
        let modern_repo_config =
            major.is_some_and(|major| major > 0) || matches!((major, minor), (Some(0), Some(minor)) if minor >= 38);
        eprintln!("jj version={version:?} modern_repo_config={modern_repo_config}");

        let output = std::process::Command::new(jj)
            .args(["--no-pager", "--color=never"])
            .args(["-R", &workspace_arg, "config", "list", "--repo"])
            .env("HOME", home.join("home"))
            .env("XDG_CONFIG_HOME", home.join("xdg/config"))
            .env("JJ_CONFIG", host_jj.join("config.toml"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        if modern_repo_config {
            assert!(stdout.contains("boss.verify"), "{stdout}");
            assert!(stdout.contains("repo-value"), "{stdout}");
        }
        let output = std::process::Command::new(jj)
            .args(["--no-pager", "--color=never"])
            .args(["-R", &workspace_arg, "config", "list", "--user"])
            .env("HOME", home.join("home"))
            .env("XDG_CONFIG_HOME", home.join("xdg/config"))
            .env_remove("JJ_CONFIG")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(stdout.contains("Host User"), "{stdout}");
    }

    home::reclaim(&home).unwrap();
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
    assert_eq!(
        classify_provider_error(r#"{"status":429,"message":"slow down"}"#),
        WorkerErrorClass::Transient
    );
    assert_eq!(
        classify_provider_error("HTTP/1.1 503 Service Unavailable"),
        WorkerErrorClass::Transient
    );
    // Status-looking digits inside ids, ports, counts, or plurals are not
    // throttling evidence.
    assert_eq!(
        classify_provider_error("request id 4290 failed on port 503 after 429 bytes"),
        WorkerErrorClass::Indeterminate
    );
    assert_eq!(
        classify_provider_error("tool timeouts waiting for pid 5031"),
        WorkerErrorClass::Indeterminate
    );
    // Permanent classes win when a message carries both.
    assert_eq!(
        classify_provider_error("AccessDeniedException: status 503, request id 429"),
        WorkerErrorClass::Permanent
    );
    assert_eq!(
        classify_provider_error("ExpiredTokenException while request timed out with 429"),
        WorkerErrorClass::Permanent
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
    assert!(
        config["provider"]["amazon-bedrock"]["options"]
            .get("endpoint")
            .is_none(),
        "production config must not pin a ConverseStream endpoint"
    );
    assert_eq!(
        std::fs::metadata(home.join("bedrock-token"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for plugin in ["boss-opencode-shared.mjs", "boss-bedrock-plugin.mjs"] {
        assert_eq!(
            std::fs::metadata(home.join(plugin)).unwrap().permissions().mode() & 0o777,
            0o600,
            "{plugin} must be provisioned privately"
        );
    }
    assert_eq!(
        std::fs::metadata(config_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o222,
        0
    );
    let directives = config::environment(&home).unwrap();
    assert!(directives.contains(&EnvDirective::Set(
        "OPENCODE_BOSS_HOME".into(),
        home.join("sessions").display().to_string()
    )));
    assert!(directives.contains(&EnvDirective::Set(
        config::BASH_DEFAULT_TIMEOUT_ENV.into(),
        "900000".into()
    )));
    let launch = OpencodeBedrockDriver::default()
        .acp_worker_launch(Some(&state.to_driver_runtime_state()), "private-run", &workspace)
        .unwrap();
    let plugin_home = directives
        .iter()
        .find_map(|directive| match directive {
            EnvDirective::Set(key, value) if key == "OPENCODE_BOSS_HOME" => Some(std::path::PathBuf::from(value)),
            _ => None,
        })
        .unwrap();
    let durable_usage = state.journal_path.with_file_name("usage.jsonl");
    assert_eq!(launch.usage_jsonl_path, Some(durable_usage.clone()));
    let throttle_parent = launch.throttle_events_path().unwrap().parent().unwrap().to_path_buf();
    let throttle_parent_meta = std::fs::symlink_metadata(&throttle_parent).unwrap();
    assert!(
        throttle_parent_meta.is_dir() && !throttle_parent_meta.file_type().is_symlink(),
        "throttle sidecar parent must be a real directory, not the <home>/sessions symlink"
    );
    assert_eq!(
        std::fs::canonicalize(&plugin_home).unwrap(),
        std::fs::canonicalize(&throttle_parent).unwrap()
    );
    // Serialized states from builds that recorded `<home>/sessions/usage.jsonl`
    // are rewritten onto the real durable directory on re-adoption.
    let mut symlinked = serde_json::to_value(&state).unwrap();
    symlinked["usage_jsonl_path"] = serde_json::json!(plugin_home.join("usage.jsonl"));
    let symlinked = DriverRuntimeState::new(symlinked);
    let adopted_launch = OpencodeBedrockDriver::default()
        .acp_worker_launch(Some(&symlinked), "private-run", &workspace)
        .unwrap();
    assert_eq!(adopted_launch.usage_jsonl_path, Some(durable_usage));
    // Serialized states from before telemetry relocation have no explicit path.
    let mut legacy = serde_json::to_value(&state).unwrap();
    legacy.as_object_mut().unwrap().remove("usage_jsonl_path");
    let legacy = DriverRuntimeState::new(legacy);
    let launch = OpencodeBedrockDriver::default()
        .acp_worker_launch(Some(&legacy), "private-run", &workspace)
        .unwrap();
    assert_eq!(launch.usage_jsonl_path, Some(home.join("usage.jsonl")));
    let usage = state.journal_path.with_file_name("usage.jsonl");
    std::fs::write(home.join("sessions/usage.jsonl"), "retained usage\n").unwrap();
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
        ("bossctl-offline enrollment token h".into(), true),
        ("/opt/boss/bin/bossctl-offline logs".into(), true),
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
    assert_eq!(std::fs::read_to_string(usage).unwrap(), "retained usage\n");
    assert_eq!(std::fs::read_to_string(state.journal_path).unwrap(), journal);
    assert!(home::assert_safe_to_delete(&home::homes_root()).is_err());
}

#[test]
fn loopback_bedrock_endpoint_is_written_and_remote_urls_are_ignored() {
    assert_eq!(
        config::loopback_bedrock_endpoint(Some("http://127.0.0.1:18791")).as_deref(),
        Some("http://127.0.0.1:18791")
    );
    assert_eq!(
        config::loopback_bedrock_endpoint(Some("http://localhost:18791")).as_deref(),
        Some("http://localhost:18791")
    );
    assert_eq!(
        config::loopback_bedrock_endpoint(Some("http://[::1]:18791")).as_deref(),
        Some("http://[::1]:18791")
    );
    assert!(config::loopback_bedrock_endpoint(Some("https://bedrock-runtime.us-east-2.amazonaws.com")).is_none());
    assert!(config::loopback_bedrock_endpoint(Some("")).is_none());
    assert!(config::loopback_bedrock_endpoint(None).is_none());

    let rendered = config::render(std::path::Path::new("/tmp/opencode-home"));
    assert!(
        rendered["provider"]["amazon-bedrock"]["options"]
            .get("endpoint")
            .is_none()
    );
}

#[test]
fn default_endpoint_override_reads_profile_endpoint_env_var_after_test_inputs() {
    let _guard = test_support::bedrock_inputs_override(
        std::path::Path::new("/tmp/unused-token"),
        Some("http://127.0.0.1:18791"),
    );
    assert_eq!(
        BEDROCK_PROFILE.default_endpoint_override().as_deref(),
        Some("http://127.0.0.1:18791")
    );
    let rendered = config::render(std::path::Path::new("/tmp/opencode-home"));
    assert_eq!(
        rendered["provider"]["amazon-bedrock"]["options"]["endpoint"].as_str(),
        Some("http://127.0.0.1:18791")
    );
}

#[test]
fn launch_scope_allows_only_local_standard_coding_workers() {
    assert!(launch_scope::check_launch_scope("opencode Bedrock", WorkerKind::Standard, false).is_ok());
    let remote = launch_scope::check_launch_scope("opencode Bedrock", WorkerKind::Standard, true).unwrap_err();
    assert_eq!(remote.to_string(), "opencode Bedrock requires a local worker host");
    let non_standard = launch_scope::check_launch_scope("opencode Bedrock", WorkerKind::Reviewer, false).unwrap_err();
    assert_eq!(
        non_standard.to_string(),
        "opencode Bedrock supports standard coding workers only"
    );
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

#[test]
fn opencode_reasoning_kill_switch_controls_rendered_config() {
    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("host");
    std::fs::create_dir_all(&host_home).unwrap();
    let _host = test_support::home_override(&host_home);
    let _homes = test_support::opencode_homes_override(&tmp.path().join("homes"));
    let _store = test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    let render = |run_id: &str| {
        let home = home::home_for_run(run_id).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        home::provision_in(&home, &workspace, run_id, "FAKE_TEST_TOKEN").unwrap();
        let config: Value =
            serde_json::from_slice(&std::fs::read(home.join("xdg/config/opencode/opencode.json")).unwrap()).unwrap();
        config["provider"]["amazon-bedrock"]["models"][config::MODEL]["reasoning"].clone()
    };

    let _on = test_support::bedrock_opencode_skip_low_reasoning_effort_override(true);
    assert_eq!(render("reasoning-kill-switch-on"), json!(false));
    drop(_on);

    let _off = test_support::bedrock_opencode_skip_low_reasoning_effort_override(false);
    assert_eq!(render("reasoning-kill-switch-off"), json!(true));
}

#[test]
fn opencode_config_and_instructions_enable_progress_updates_without_changing_other_drivers() {
    let home = std::path::Path::new("/tmp/opencode-config-check");
    let rendered = config::render_with_endpoint(home, None);
    assert_eq!(
        rendered["instructions"],
        json!([home.join("AGENTS.md")]),
        "opencode config must load the driver's per-run AGENTS.md instructions"
    );
    assert_eq!(
        rendered["provider"]["amazon-bedrock"]["models"][config::MODEL]["reasoning"],
        json!(true),
        "default-off skip flag keeps reasoning=true and the low-effort request shape"
    );

    let opencode_driver = OpencodeBedrockDriver::default();
    for pinned in [true, false] {
        let preamble = opencode_driver.agent_rules_preamble(pinned);
        assert!(
            preamble.contains("Write short progress updates in one or two sentences when starting, when changing direction, and at the end."),
            "opencode preamble must instruct short progress updates: {preamble}"
        );
        assert!(
            preamble.contains("do not write a message with every tool call"),
            "opencode preamble must avoid per-tool-call chatter: {preamble}"
        );

        let other_drivers: [(&str, Box<dyn AgentDriver>); 5] = [
            ("claude", Box::new(ClaudeDriver)),
            ("codex", Box::new(CodexDriver::default())),
            ("grok", Box::new(GrokDriver::default())),
            ("agy", Box::new(AgyDriver::default())),
            ("kiro", Box::new(KiroDriver::default())),
        ];
        for (name, other) in other_drivers {
            let other_preamble = other.agent_rules_preamble(pinned);
            assert!(
                !other_preamble.contains("Write short progress updates"),
                "{name} driver preamble must remain unchanged: {other_preamble}"
            );
        }
    }
}

#[test]
fn only_the_opencode_preamble_carries_the_bazel_timeout_guidance() {
    let opencode = OpencodeBedrockDriver::default().agent_rules_preamble(true);
    assert!(opencode.contains("7200000 ms"));
    assert!(opencode.contains("shell tool's `timeout` parameter"));
    assert!(opencode.contains("Let a running Bazel command finish"));

    let registry = DriverRegistry::default();
    let mut checked = 0;
    for slug in registry.slugs() {
        let driver = registry.require(slug).unwrap();
        if driver.descriptor().harness == HARNESS_OPENCODE {
            continue;
        }
        let preamble = driver.agent_rules_preamble(true);
        assert!(
            !preamble.contains("7200000 ms"),
            "driver {slug} preamble unexpectedly mentions the opencode timeout value"
        );
        assert!(
            !preamble.contains("Let a running Bazel command finish"),
            "driver {slug} preamble unexpectedly carries the opencode Bazel finish guidance"
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "expected at least one non-opencode driver in DriverRegistry"
    );
}

#[test]
fn teardown_reports_unreadable_runtime_state() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for state in [
        json!({"harness": HARNESS_OPENCODE}),
        json!({"codex_home": "/old/home"}),
        json!({}),
    ] {
        let error = runtime
            .block_on(OpencodeBedrockDriver::default().teardown_workspace(
                None,
                "corrupt-state",
                Some(&DriverRuntimeState::new(state)),
            ))
            .unwrap_err();
        assert!(format!("{error:#}").contains("missing field"), "{error:#}");
    }
}
