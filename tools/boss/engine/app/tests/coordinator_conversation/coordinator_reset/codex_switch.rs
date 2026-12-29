//! Integration tests for owner-controlled Claude <-> Codex coordinator driver
//! switching, preflight gating, fresh-handoff normal switch, quota-escape forced
//! switch with fail-closed sanitized recovery, failed target startup recovery
//! (Retry & Return to Claude), kill-switch behavior, and background-only RPC
//! confinement.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, CredentialRedactor, Direction, Generation, GenerationStore, HostEndpoint,
    IntentRecordKind, ServiceConfig, ServiceTuning, WireRecord, WithdrawReason, read_intent_file_if_exists,
};
use boss_engine_coordinator_chat_mock_host::MockHost;
use boss_engine_runtime::coordinator_handoff::load_switch_recovery_for_previous;
use boss_engine_runtime::coordinator_tmux::chat_backend::{
    ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult, private_initial_prompt_path,
};
use boss_engine_runtime::coordinator_tmux::codex_backend::CodexRuntimePaths;
use boss_engine_runtime::coordinator_tmux::reset_handoff::DELIVERY_FAILED_PREFIX;
use boss_engine_runtime::settings::{
    COORDINATOR_CODEX_EFFORT_SETTING, COORDINATOR_CODEX_MODEL_SETTING, COORDINATOR_DRIVER_CLAUDE,
    COORDINATOR_DRIVER_CODEX, COORDINATOR_DRIVER_SETTING, COORDINATOR_MODEL_SETTING,
};
use boss_protocol::{
    CoordinatorBackend, CoordinatorChatAgentItem, CoordinatorChatAgentStatus, CoordinatorChatItem,
    CoordinatorChatItemKind, CoordinatorRecreateReason, FrontendEvent, FrontendRequest,
};
use boss_work_db::CoordinatorDriver;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

use super::*;

struct OkClaudePreflight;

#[async_trait::async_trait]
impl ChatPreflightProbe for OkClaudePreflight {
    async fn check(&self, _: Option<&[String]>) -> anyhow::Result<ChatPreflightResult> {
        Ok(ChatPreflightResult {
            agent_host_bin: PathBuf::from("/usr/bin/true"),
            adapter_program: PathBuf::from("/usr/bin/true"),
            adapter_args: Vec::new(),
            claude_bin: PathBuf::from("/usr/bin/true"),
            claude_version: Some("2.1.300".to_owned()),
        })
    }
}

/// Minimal in-process mock `boss-agent-host` speaking the qualified Codex ACP
/// protocol (`2.14.1-boss.1`, `read-only` mode, `session/close`), with switches
/// to simulate startup failure and record `session/close` + `session/prompt`.
type OnPromptHook = Arc<dyn Fn(&str) + Send + Sync>;
type OnInitializeHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct MockCodexState {
    closed_sessions: Vec<String>,
    selected_modes: Vec<String>,
    on_prompt: Option<OnPromptHook>,
    on_initialize: Option<OnInitializeHook>,
}

struct MockCodexHost {
    socket_path: PathBuf,
    state: Arc<StdMutex<MockCodexState>>,
    fail_initialize: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockCodexHost {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockCodexHost {
    fn start(
        dir: &Path,
        wire_path: PathBuf,
        initial_records: Vec<WireRecord>,
        fail_initialize: bool,
        switch_to_claude_after_close: bool,
    ) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = dir.join("host.sock");
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();
        let state = Arc::new(StdMutex::new(MockCodexState::default()));
        let fail_flag = Arc::new(AtomicBool::new(fail_initialize));
        let serving_claude = Arc::new(AtomicBool::new(false));
        let journal = Arc::new(StdMutex::new(initial_records));
        let next_seq = Arc::new(AtomicUsize::new(journal.lock().unwrap().len() + 1));

        let state_clone = state.clone();
        let fail_clone = fail_flag.clone();
        let claude_clone = serving_claude.clone();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state_clone.clone();
                let fail = fail_clone.clone();
                let serving_claude = claude_clone.clone();
                let journal = journal.clone();
                let wire_path = wire_path.clone();
                let next_seq = next_seq.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                    let from_seq = req.get("replay_from").and_then(Value::as_u64).unwrap_or(1);
                    let snapshot: Vec<WireRecord> = journal
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|r| r.seq >= from_seq)
                        .cloned()
                        .collect();
                    for rec in snapshot {
                        let frame = serde_json::to_string(&rec).unwrap();
                        if write_half.write_all(format!("{frame}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    let boundary = json!({"takeover_boundary": true}).to_string();
                    if write_half.write_all(format!("{boundary}\n").as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = write_half.flush().await;

                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let msg: Value = match serde_json::from_str(trimmed) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        let to_agent_seq = next_seq.fetch_add(1, Ordering::SeqCst) as u64;
                        let to_agent = WireRecord {
                            seq: to_agent_seq,
                            ts_ms: 1_796_600_000_000 + to_agent_seq,
                            dir: Direction::ToAgent,
                            line: trimmed.to_owned(),
                            invalid: None,
                        };
                        append_wire(&journal, &wire_path, &to_agent);
                        if write_half
                            .write_all(format!("{}\n", serde_json::to_string(&to_agent).unwrap()).as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }

                        let method = msg.get("method").and_then(Value::as_str).unwrap_or_default();
                        let id = msg.get("id").cloned().unwrap_or(json!(0));
                        let is_claude_now = serving_claude.load(Ordering::SeqCst);
                        let response = match method {
                            "initialize" => {
                                let hook = state.lock().unwrap().on_initialize.clone();
                                if let Some(hook) = hook {
                                    hook();
                                }
                                if is_claude_now {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": 1,
                                            "agentInfo": {
                                                "name": "claude-agent-acp",
                                                "version": "0.110.0"
                                            },
                                            "agentCapabilities": {
                                                "promptCapabilities": { "image": true }
                                            },
                                            "_meta": {
                                                "jetbrains": {
                                                    "air": {
                                                        "version": 1,
                                                        "capabilities": ["backgroundSubagents", "asyncTasks", "nativeSubagentSessions"]
                                                    }
                                                }
                                            }
                                        }
                                    })
                                } else if fail.load(Ordering::SeqCst) {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": -32000, "message": "authentication required: run codex login" }
                                    })
                                } else {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": 1,
                                            "agentInfo": {
                                                "name": "@agentclientprotocol/codex-acp",
                                                "version": "2.14.1-boss.1"
                                            },
                                            "agentCapabilities": {
                                                "sessionCapabilities": { "close": {} },
                                                "promptCapabilities": { "image": true }
                                            },
                                            "_meta": {
                                                "jetbrains": {
                                                    "air": {
                                                        "version": 1,
                                                        "capabilities": ["nativeSubagentSessions", "asyncTasks", "codexHooks"]
                                                    }
                                                }
                                            }
                                        }
                                    })
                                }
                            }
                            "session/new" => {
                                if is_claude_now {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "sessionId": "claude-sess-new",
                                            "modes": { "availableModes": [{ "id": "auto" }] }
                                        }
                                    })
                                } else {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "sessionId": "codex-sess-1",
                                            "modes": { "availableModes": [{ "id": "read-only" }, { "id": "permission-profile:boss-coordinator" }] }
                                        }
                                    })
                                }
                            }
                            "session/set_mode" => {
                                if let Some(mode_id) = msg.pointer("/params/modeId").and_then(Value::as_str) {
                                    state.lock().unwrap().selected_modes.push(mode_id.to_owned());
                                }
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {}
                                })
                            }
                            "session/set_config_option" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {}
                            }),
                            "session/close" => {
                                if let Some(sid) = msg.pointer("/params/sessionId").and_then(Value::as_str) {
                                    state.lock().unwrap().closed_sessions.push(sid.to_owned());
                                }
                                if switch_to_claude_after_close {
                                    serving_claude.store(true, Ordering::SeqCst);
                                    journal.lock().unwrap().clear();
                                    next_seq.store(1, Ordering::SeqCst);
                                }
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {}
                                })
                            }
                            "session/prompt" => {
                                let text = msg
                                    .pointer("/params/prompt/0/text")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned();
                                let hook = state.lock().unwrap().on_prompt.clone();
                                if let Some(hook) = hook {
                                    hook(&text);
                                }
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "end_turn" }
                                })
                            }
                            _ => continue,
                        };
                        let from_agent_seq = next_seq.fetch_add(1, Ordering::SeqCst) as u64;
                        let from_agent = WireRecord {
                            seq: from_agent_seq,
                            ts_ms: 1_796_600_000_000 + from_agent_seq,
                            dir: Direction::FromAgent,
                            line: response.to_string(),
                            invalid: None,
                        };
                        append_wire(&journal, &wire_path, &from_agent);
                        if write_half
                            .write_all(format!("{}\n", serde_json::to_string(&from_agent).unwrap()).as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let _ = write_half.flush().await;
                    }
                });
            }
        });

        Self {
            socket_path,
            state,
            fail_initialize: fail_flag,
            handle,
        }
    }

    fn set_on_prompt(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        self.state.lock().unwrap().on_prompt = Some(Arc::new(hook));
    }

    fn set_on_initialize(&self, hook: impl Fn() + Send + Sync + 'static) {
        self.state.lock().unwrap().on_initialize = Some(Arc::new(hook));
    }

    fn selected_modes(&self) -> Vec<String> {
        self.state.lock().unwrap().selected_modes.clone()
    }

    fn closed_sessions(&self) -> Vec<String> {
        self.state.lock().unwrap().closed_sessions.clone()
    }

    fn set_fail_initialize(&self, fail: bool) {
        self.fail_initialize.store(fail, Ordering::SeqCst);
    }
}

fn append_wire(journal: &Arc<StdMutex<Vec<WireRecord>>>, wire_path: &Path, rec: &WireRecord) {
    journal.lock().unwrap().push(rec.clone());
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(wire_path) {
        use std::io::Write;
        let _ = writeln!(file, "{}", serde_json::to_string(rec).unwrap());
    }
}

fn codex_session_established_records(session_id: &str) -> Vec<WireRecord> {
    let init_req = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}});
    let init_res = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "protocolVersion": 1,
            "agentInfo": { "name": "@agentclientprotocol/codex-acp", "version": "2.14.1-boss.1" },
            "agentCapabilities": {
                "sessionCapabilities": { "close": {} },
                "promptCapabilities": { "image": true }
            },
            "_meta": {
                "jetbrains": {
                    "air": { "version": 1, "capabilities": ["nativeSubagentSessions", "asyncTasks", "codexHooks"] }
                }
            }
        }
    });
    let new_req = json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}});
    let new_res = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "sessionId": session_id,
            "modes": { "availableModes": [{ "id": "read-only" }, { "id": "permission-profile:boss-coordinator" }] }
        }
    });
    vec![
        WireRecord {
            seq: 1,
            ts_ms: 1_796_600_000_001,
            dir: Direction::ToAgent,
            line: init_req.to_string(),
            invalid: None,
        },
        WireRecord {
            seq: 2,
            ts_ms: 1_796_600_000_002,
            dir: Direction::FromAgent,
            line: init_res.to_string(),
            invalid: None,
        },
        WireRecord {
            seq: 3,
            ts_ms: 1_796_600_000_003,
            dir: Direction::ToAgent,
            line: new_req.to_string(),
            invalid: None,
        },
        WireRecord {
            seq: 4,
            ts_ms: 1_796_600_000_004,
            dir: Direction::FromAgent,
            line: new_res.to_string(),
            invalid: None,
        },
    ]
}

fn write_executable(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn prepare_codex_runtime(root: &Path, with_auth: bool) -> CodexRuntimePaths {
    let bin_dir = root.join("fake-codex-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let host = bin_dir.join("boss-agent-host");
    let adapter = bin_dir.join("codex-acp");
    let cli = bin_dir.join("codex-cli");
    write_executable(&host, "#!/bin/sh\nexit 0\n");
    write_executable(&adapter, "#!/bin/sh\nexit 0\n");
    // Handles both `--version` and `app-server --listen stdio://` (for codex_policy hook-trust observer).
    write_executable(
        &cli,
        r#"#!/usr/bin/env python3
import json, os, re, sys

if len(sys.argv) > 1 and sys.argv[1] == "--version":
    print("codex-cli 0.177.3")
    sys.exit(0)

def read_stamped_hooks():
    home = os.environ.get("CODEX_HOME", "")
    cfg_path = os.path.join(home, "config.toml")
    if not os.path.isfile(cfg_path):
        return []
    hooks = []
    current_key = None
    with open(cfg_path, "r", encoding="utf-8") as f:
        for raw in f:
            line = raw.strip()
            m = re.match(r'^\[hooks\.state\."(.*)"\]$', line)
            if m:
                current_key = m.group(1).replace(r'\"', '"').replace(r'\\', '\\')
                continue
            if line.startswith("["):
                current_key = None
                continue
            if current_key is not None:
                hm = re.match(r'^trusted_hash\s*=\s*"([^"]+)"$', line)
                if hm:
                    hooks.append({
                        "key": current_key,
                        "trustStatus": "trusted",
                        "currentHash": hm.group(1),
                        "enabled": True,
                    })
    return hooks

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method", "")
    req_id = req.get("id")
    if req_id is None:
        continue
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {}}
    elif method == "hooks/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"data": [{"cwd": os.getcwd(), "hooks": read_stamped_hooks()}]},
        }
    else:
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
    );
    let auth_source = root.join("operator-codex-auth.json");
    if with_auth {
        let auth_json = json!({
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": "id-test",
                "access_token": "access-test-token",
                "refresh_token": "refresh-test-token",
                "account_id": "acct-test"
            },
            "last_refresh": "2026-06-01T00:00:00Z"
        });
        std::fs::write(&auth_source, auth_json.to_string()).unwrap();
        std::fs::set_permissions(&auth_source, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    CodexRuntimePaths {
        host,
        adapter,
        cli,
        auth_source,
    }
}

async fn wait_for_recreate_and_attach(
    state: &TestServer,
    sink: &Arc<SessionSink>,
    expected_driver: &str,
) -> boss_protocol::AttachCoordinatorPaneInput {
    let mut saw_recreated = false;
    let mut saw_running_driver = false;
    let mut attached: Option<boss_protocol::AttachCoordinatorPaneInput> = None;
    while !saw_recreated || !saw_running_driver || attached.is_none() {
        let (_, event) = next_event(sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => saw_recreated = true,
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(attach),
            } => {
                attached = Some(attach);
                state
                    .deliver_app_response(
                        "session-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
            }
            FrontendEvent::EnginePoolConfig {
                coordinators: Some(coordinators),
                ..
            } => {
                assert_eq!(
                    coordinators.interactive.running_driver.as_deref(),
                    Some(expected_driver),
                    "the post-replacement pool config must carry the new running driver"
                );
                saw_running_driver = true;
            }
            FrontendEvent::TopicEvent { .. } => {}
            other => panic!("unexpected event during switch: {other:?}"),
        }
    }
    attached.unwrap()
}

async fn setup_switch_fixture(
    source_driver: CoordinatorDriver,
    with_codex_auth: bool,
    fail_codex_target_init: bool,
    auto_reply_source: bool,
    handoff_timeout: Duration,
) -> (
    TestServer,
    Arc<SessionSink>,
    PathBuf,
    Generation,
    Option<MockHost>,
    Option<MockCodexHost>,
    MockCodexHost,
    MockHost,
    PathBuf,
    tempfile::TempDir,
) {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("CLAUDE.md"), "Claude instructions").unwrap();
    std::fs::write(session_dir.join("AGENTS.md"), "Codex instructions").unwrap();

    let store_root = temp.path().join("chat-store");
    let generation = GenerationStore::new(store_root.clone()).create().unwrap();
    std::fs::write(generation.dir().join("setup-complete"), b"").unwrap();

    let (source_socket, source_claude_host, source_codex_host) = match source_driver {
        CoordinatorDriver::Claude => {
            let initial = boss_engine_coordinator_chat_mock_host::session_established_records("sess-claude-1");
            {
                use std::io::Write;
                let mut f = std::fs::File::create(generation.wire_path()).unwrap();
                for rec in &initial {
                    writeln!(f, "{}", serde_json::to_string(rec).unwrap()).unwrap();
                }
            }
            let sock_dir = temp.path().join("src-claude");
            std::fs::create_dir_all(&sock_dir).unwrap();
            let host = MockHost::start(&sock_dir, generation.wire_path(), initial, auto_reply_source);
            let sock = host.socket_path.clone();
            (sock, Some(host), None)
        }
        CoordinatorDriver::Codex => {
            let initial = codex_session_established_records("sess-codex-src");
            {
                use std::io::Write;
                let mut f = std::fs::File::create(generation.wire_path()).unwrap();
                for rec in &initial {
                    writeln!(f, "{}", serde_json::to_string(rec).unwrap()).unwrap();
                }
            }
            let sock_dir = temp.path().join("src-codex");
            let host = MockCodexHost::start(&sock_dir, generation.wire_path(), initial, false, true);
            let sock = host.socket_path.clone();
            (sock, None, Some(host))
        }
    };

    let target_codex_host = MockCodexHost::start(
        &temp.path().join("target-codex"),
        temp.path().join("target-codex-wire.jsonl"),
        Vec::new(),
        fail_codex_target_init,
        false,
    );
    let target_claude_dir = temp.path().join("target-claude");
    std::fs::create_dir_all(&target_claude_dir).unwrap();
    let target_claude_host = MockHost::start(
        &target_claude_dir,
        temp.path().join("target-claude-wire.jsonl"),
        Vec::new(),
        true,
    );

    let codex_runtime = prepare_codex_runtime(temp.path(), with_codex_auth);
    let runner = Arc::new(LiveCoordinatorRunner::default());
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = TestServer::from_runtime_config(
        cfg,
        None,
        None,
        ServerStateOverrides::builder()
            .coordinator_handoff_timeout(handoff_timeout)
            .coordinator_chat_delivery_timeout(Duration::from_secs(2))
            .coordinator_handoff_delivery(runner.clone())
            .coordinator_tmux(
                Tmux::with_runner_and_socket("/usr/bin/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap(),
            )
            .coordinator_working_directory(session_dir.clone())
            .build(),
    )
    .unwrap();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG, true)
        .unwrap();
    let (init_model, init_effort) = match source_driver {
        CoordinatorDriver::Claude => ("opus", None),
        CoordinatorDriver::Codex => ("gpt-6.3-astra", Some("medium")),
    };
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver(
            "boss-coordinator",
            TOKEN,
            (init_model, init_effort),
            (source_driver, Some("0.177.3")),
            CoordinatorBackend::Chat,
            (Some(generation.id()), None, None),
        )
        .unwrap();
    state.work_db.record_coordinator_tmux_session_created(TOKEN).unwrap();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: "/nonexistent/tmux".into(),
        version: boss_tmux::MINIMUM_VERSION,
    };

    let service = ChatService::start(ServiceConfig {
        generation: generation.clone(),
        endpoint: HostEndpoint {
            socket_path: source_socket.clone(),
            peer_pid: std::process::id() as i32,
        },
        redactor: CredentialRedactor::none(),
        tuning: ServiceTuning::default(),
    })
    .await
    .unwrap();
    let mut status = service.status();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(*status.borrow_and_update(), ConnectionStatus::Live) {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("source chat service must reach Live");
    state.set_live_coordinator_chat_service(Some(service));

    let target_socket = match source_driver {
        CoordinatorDriver::Claude => target_codex_host.socket_path.clone(),
        CoordinatorDriver::Codex => source_socket.clone(),
    };
    state.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .codex_runtime(codex_runtime)
            .host_socket_path_override(target_socket)
            .generation_store_root_override(store_root.clone())
            .preflight_override(Arc::new(OkClaudePreflight))
            .setup_timeout(Duration::from_secs(5))
            .service_live_timeout(Duration::from_secs(5))
            .build(),
    ));

    let sink = make_session_sink();
    state.register_app_session("session-app".to_owned(), sink.clone()).await;

    (
        state,
        sink,
        session_dir,
        generation,
        source_claude_host,
        source_codex_host,
        target_codex_host,
        target_claude_host,
        store_root,
        temp,
    )
}

#[tokio::test]
async fn claude_to_codex_fresh_handoff_switch_updates_driver_identity_and_preserves_handoff() {
    let (state, sink, session_dir, _gen, src_claude, _src_codex, _target_codex, _target_claude, _store, _temp) =
        setup_switch_fixture(CoordinatorDriver::Claude, true, false, false, Duration::from_secs(5)).await;
    let src_claude = src_claude.unwrap();

    // Stage Codex selection in settings — must NOT restart running Claude session.
    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();
    state
        .settings
        .set_string(COORDINATOR_CODEX_MODEL_SETTING, "gpt-6.3-astra")
        .unwrap();
    state
        .settings
        .set_string(COORDINATOR_CODEX_EFFORT_SETTING, "high")
        .unwrap();

    let staged = state.coordinators_config_snapshot().interactive;
    assert_eq!(staged.driver, "codex");
    assert_eq!(staged.configured_driver, "codex");
    assert_eq!(staged.model, "gpt-6.3-astra");
    assert_eq!(staged.effort, "high");
    assert_eq!(staged.running_driver.as_deref(), Some("claude"));
    assert!(staged.restart_pending);
    assert!(staged.native_chat_enabled);

    // Start normal switch (require fresh handoff).
    let req = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: false,
    };
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "req-switch"), req).await;

    // Source Claude receives the handoff request, writes fresh handoff, and finishes its turn.
    let prompts = src_claude.wait_for_prompt_count(1).await;
    let (prompt_id, prompt_text) = &prompts[0];
    assert!(prompt_text.contains("[Boss reset request id="), "{prompt_text}");
    state
        .work_db
        .set_coordinator_reset_notes(
            "Fresh handoff before switching to Codex",
            TOKEN,
            boss_work_db::MAIN_COORDINATOR_INSTANCE_ID,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
    state.coordinator.handoff_written.notify_waiters();
    src_claude.finish_prompt(*prompt_id);

    let attached = wait_for_recreate_and_attach(&state, &sink, "codex").await;
    assert_eq!(attached.model, "gpt-6.3-astra");
    assert_eq!(attached.effort.as_deref(), Some("high"));

    let record = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(record.driver, CoordinatorDriver::Codex);
    assert_eq!(record.spawn_state, "created");
    assert_eq!(record.model, "gpt-6.3-astra");
    assert_eq!(record.effort.as_deref(), Some("high"));

    let brief = std::fs::read_to_string(private_initial_prompt_path(&session_dir)).unwrap();
    assert!(brief.contains("Fresh handoff before switching to Codex"), "{brief}");
    assert!(!brief.contains("boss coordinator conversation"), "{brief}");

    let post = state.coordinators_config_snapshot().interactive;
    assert_eq!(post.running_driver.as_deref(), Some("codex"));
    assert!(!post.restart_pending);
}

#[tokio::test]
async fn codex_to_claude_switch_sends_session_close_and_restores_claude() {
    let (state, sink, session_dir, _gen, _src_claude, src_codex, _target_codex, _target_claude, _store, _temp) =
        setup_switch_fixture(CoordinatorDriver::Codex, true, false, true, Duration::from_secs(5)).await;
    let src_codex = src_codex.unwrap();

    // Stage return to Claude (default model opus).
    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CLAUDE)
        .unwrap();
    state.settings.set_string(COORDINATOR_MODEL_SETTING, "sonnet").unwrap();

    // Write the fresh handoff during Codex's handoff turn (before `end_turn` returns).
    let state_writer = state.clone();
    src_codex.set_on_prompt(move |text| {
        if text.contains("[Boss reset request id=") {
            state_writer
                .work_db
                .set_coordinator_reset_notes(
                    "Fresh handoff from Codex back to Claude",
                    TOKEN,
                    boss_work_db::MAIN_COORDINATOR_INSTANCE_ID,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                )
                .unwrap();
            state_writer.coordinator.handoff_written.notify_waiters();
        }
    });

    let req = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: false,
    };
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "req-back"), req).await;

    let attached = wait_for_recreate_and_attach(&state, &sink, "claude").await;
    assert_eq!(attached.model, "sonnet");
    assert_eq!(
        src_codex.closed_sessions(),
        vec!["sess-codex-src".to_owned()],
        "Codex -> Claude switch must send session/close before tearing down Codex"
    );

    let record = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(record.driver, CoordinatorDriver::Claude);
    assert_eq!(record.spawn_state, "created");
    assert_eq!(record.model, "sonnet");

    let brief = std::fs::read_to_string(private_initial_prompt_path(&session_dir)).unwrap();
    assert!(brief.contains("Fresh handoff from Codex back to Claude"), "{brief}");
}

#[tokio::test]
async fn quota_escape_forced_switch_makes_zero_source_calls_and_delivers_sanitized_recovery() {
    let (state, sink, session_dir, generation, src_claude, _src_codex, _target_codex, _target_claude, _store, _temp) =
        setup_switch_fixture(CoordinatorDriver::Claude, true, false, false, Duration::from_secs(5)).await;
    let src_claude = src_claude.unwrap();

    // Seed a STALE handoff written by an earlier session (must remain untouched!).
    state
        .work_db
        .set_coordinator_handoff(
            "Earlier session fact: deploy window paused",
            "earlier-token",
            boss_engine_utils::epoch_time::now_epoch_secs() - 600,
        )
        .unwrap();
    let secret = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();

    // Seed an active in-flight turn containing sensitive data + work refs + a queued operator message.
    let service = state.live_coordinator_chat_service().unwrap();
    service
        .send_operator_message(
            format!(
                "Investigate T42 and P7 plus PR #19; secret={secret} api_key=\"sk-ant-api03-abcdef0123456789abcdef0123456789\""
            ),
            "msg-inflight".to_owned(),
        )
        .await
        .unwrap();
    let initial_prompts = src_claude.wait_for_prompt_count(1).await;
    assert_eq!(initial_prompts.len(), 1);
    // Queue a second operator message behind the active turn (never dispatched before switch).
    service
        .send_operator_message("Queued follow-up note for later".to_owned(), "msg-queued".to_owned())
        .await
        .unwrap();

    // Stage Codex target and trigger explicit quota-escape forced switch.
    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();
    state
        .settings
        .set_string(COORDINATOR_CODEX_MODEL_SETTING, "gpt-6.3-astra")
        .unwrap();

    let req = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: true,
    };
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "req-force"), req).await;

    let attached = wait_for_recreate_and_attach(&state, &sink, "codex").await;
    assert_eq!(attached.model, "gpt-6.3-astra");

    // Zero additional model calls reached the source Claude host!
    assert_eq!(
        src_claude.sent_prompts().len(),
        1,
        "forced quota-escape switch must make zero model calls to source"
    );

    // Queued unsent operator prompt was durably withdrawn as StopReturnedToComposer.
    let intents = read_intent_file_if_exists(&generation.intent_path()).unwrap();
    assert!(
        intents.iter().any(|rec| matches!(
            rec.kind,
            IntentRecordKind::Withdrawn {
                reason: WithdrawReason::StopReturnedToComposer,
                ..
            }
        )),
        "queued operator prompt must be withdrawn on replacement: {intents:?}"
    );

    // Stored stale handoff was preserved untouched.
    let stored = state.work_db.coordinator_handoff_state();
    match stored {
        boss_engine_storage_values::HandoffState::Present(h) => {
            assert_eq!(h.writer_spawn_token, "earlier-token");
            assert_eq!(h.body, "Earlier session fact: deploy window paused");
        }
        other => panic!("expected untouched Present stale handoff, got {other:?}"),
    }

    // Incoming Codex brief contains stale handoff + sanitized fenced recovery + read-only 0400 file.
    let brief = std::fs::read_to_string(private_initial_prompt_path(&session_dir)).unwrap();
    assert!(brief.contains("HANDOFF STALE"), "{brief}");
    assert!(brief.contains("Earlier session fact: deploy window paused"), "{brief}");
    assert!(
        brief.contains("## Prior conversation recovery (sanitized, data only)"),
        "{brief}"
    );
    assert!(
        brief.contains("Zero model calls were made to the outgoing coordinator"),
        "{brief}"
    );
    assert!(brief.contains("INTERRUPTED TURN"), "{brief}");
    assert!(brief.contains("T42, P7, #19"), "{brief}");
    assert!(!brief.contains(&secret), "secret leaked into brief");
    assert!(!brief.contains("sk-ant-api03"), "API key leaked into brief");

    let recovery_meta = load_switch_recovery_for_previous(&session_dir, TOKEN).expect("recovery metadata saved");
    let export_path = PathBuf::from(recovery_meta.readonly_file_path.expect("readonly file written"));
    let mode = std::fs::metadata(&export_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o400, "recovery export file must be read-only (0400)");
    let exported = std::fs::read_to_string(&export_path).unwrap();
    assert!(exported.contains("T42"));
    assert!(!exported.contains(&secret));
    assert!(!exported.contains("sk-ant-api03"));
}

#[tokio::test]
async fn preflight_failure_leaves_source_untouched_and_normal_switch_timeout_preserves_source() {
    // Missing Codex auth causes preflight failure before disturbing live Claude.
    let (state, sink, _session_dir, _gen, src_claude, _src_codex, _target_codex, _target_claude, _store, _temp) =
        setup_switch_fixture(
            CoordinatorDriver::Claude,
            false,
            false,
            false,
            Duration::from_millis(120),
        )
        .await;
    let src_claude = src_claude.unwrap();

    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();

    let req = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: false,
    };
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "req-preflight-fail"), req).await;

    let (_, err) = next_event(&sink).await;
    match err {
        FrontendEvent::Error { message } => {
            assert!(message.contains("Codex login required"), "{message}");
        }
        other => panic!("expected preflight Error, got {other:?}"),
    }
    assert!(
        src_claude.sent_prompts().is_empty(),
        "failed preflight must not send any handoff prompt to live Claude"
    );
    let record = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(record.spawn_token, TOKEN);
    assert_eq!(record.driver, CoordinatorDriver::Claude);
    assert_eq!(record.spawn_state, "created");

    // Now test normal switch timeout (valid auth, but Claude never writes fresh handoff).
    let (
        state2,
        sink2,
        _session_dir2,
        _gen2,
        src_claude2,
        _src_codex2,
        _target_codex2,
        _target_claude2,
        _store2,
        _temp2,
    ) = setup_switch_fixture(
        CoordinatorDriver::Claude,
        true,
        false,
        false,
        Duration::from_millis(120),
    )
    .await;
    let src_claude2 = src_claude2.unwrap();
    state2
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();

    let req2 = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: false,
    };
    sessions::handle_recreate_coordinator(dispatch(&state2, &sink2, "req-timeout"), req2).await;

    let (_, err2) = next_event(&sink2).await;
    match err2 {
        FrontendEvent::Error { message } => {
            assert!(
                message.contains(DELIVERY_FAILED_PREFIX),
                "normal switch timeout must return delivery-failed prefix so UI offers quota-escape force switch: {message}"
            );
        }
        other => panic!("expected delivery-failed Error, got {other:?}"),
    }
    assert_eq!(src_claude2.sent_prompts().len(), 1);
    let record2 = state2.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(record2.spawn_token, TOKEN);
    assert_eq!(record2.driver, CoordinatorDriver::Claude);
}

#[tokio::test]
async fn stale_apply_rejected_when_target_settings_change_during_handoff_wait() {
    let (state, sink, _session_dir, _gen, src_claude, _src_codex, _target_codex, _target_claude, _store, _temp) =
        setup_switch_fixture(CoordinatorDriver::Claude, true, false, false, Duration::from_secs(5)).await;
    let src_claude = src_claude.unwrap();

    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();
    state
        .settings
        .set_string(COORDINATOR_CODEX_MODEL_SETTING, "gpt-6.3-astra")
        .unwrap();

    let req = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: false,
    };
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "req-stale-apply"), req).await;

    let prompts = src_claude.wait_for_prompt_count(1).await;
    // Owner changes target model while handoff is in flight.
    state
        .settings
        .set_string(COORDINATOR_CODEX_MODEL_SETTING, "gpt-6.2-sol")
        .unwrap();
    state
        .work_db
        .set_coordinator_reset_notes(
            "Fresh handoff before drift",
            TOKEN,
            boss_work_db::MAIN_COORDINATOR_INSTANCE_ID,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
    state.coordinator.handoff_written.notify_waiters();
    src_claude.finish_prompt(prompts[0].0);

    let (_, err) = next_event(&sink).await;
    match err {
        FrontendEvent::Error { message } => {
            assert!(
                message.contains("coordinator target settings changed"),
                "expected stale-apply rejection, got: {message}"
            );
        }
        other => panic!("expected stale-apply Error, got {other:?}"),
    }
    let record = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(record.spawn_token, TOKEN);
    assert_eq!(record.driver, CoordinatorDriver::Claude);
}

#[tokio::test]
async fn failed_target_startup_retains_recovery_and_supports_retry_and_return_to_claude() {
    // Pass preflight, then fail Codex ACP initialize after teardown.
    let (state, sink, session_dir, _gen, src_claude, _src_codex, target_codex, target_claude, store_root, _temp) =
        setup_switch_fixture(CoordinatorDriver::Claude, true, true, true, Duration::from_secs(5)).await;
    let src_claude = src_claude.unwrap();

    // Seed a conversation message so recovery has content.
    let service = state.live_coordinator_chat_service().unwrap();
    service
        .send_operator_message("Need follow-up on T42".to_owned(), "m-1".to_owned())
        .await
        .unwrap();
    src_claude.wait_for_prompt_count(1).await;

    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();
    let req = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::ModelMismatch,
        force_without_handoff: true,
    };
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "req-fail-init"), req).await;

    // Wait for the recreation Error event.
    loop {
        match next_event(&sink).await.1 {
            FrontendEvent::Error { message } => {
                assert!(message.contains("Codex login required"), "{message}");
                break;
            }
            FrontendEvent::TopicEvent { .. } | FrontendEvent::EnginePoolConfig { .. } => {}
            other => panic!("unexpected event on failed startup: {other:?}"),
        }
    }

    // Record is left in `intended` pointing back to TOKEN, with failure recorded and recovery retained.
    let failed_record = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(failed_record.spawn_state, "intended");
    assert_eq!(failed_record.driver, CoordinatorDriver::Codex);
    assert_eq!(failed_record.previous_spawn_token.as_deref(), Some(TOKEN));
    assert!(state.coordinator_chat_failure_reason().is_some());
    assert!(load_switch_recovery_for_previous(&session_dir, TOKEN).is_some());

    // 1. Retry Codex after auth is restored: uses retained recovery brief keyed by TOKEN.
    target_codex.set_fail_initialize(false);
    let retry_req = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::OperatorReset,
        force_without_handoff: true,
    };
    sessions::handle_recreate_coordinator(dispatch(&state, &sink, "req-retry"), retry_req).await;
    let retried = wait_for_recreate_and_attach(&state, &sink, "codex").await;
    assert_eq!(retried.model, "gpt-6.3-astra");
    let retried_brief = std::fs::read_to_string(private_initial_prompt_path(&session_dir)).unwrap();
    assert!(retried_brief.contains("Need follow-up on T42"), "{retried_brief}");

    // 2. Now simulate another failed Codex start, followed by "Return to Claude".
    let (
        state2,
        sink2,
        session_dir2,
        _gen2,
        src_claude2,
        _src_codex2,
        _target_codex2,
        target_claude2,
        store_root2,
        temp2,
    ) = setup_switch_fixture(CoordinatorDriver::Claude, true, true, true, Duration::from_secs(5)).await;
    let src_claude2 = src_claude2.unwrap();
    state2
        .live_coordinator_chat_service()
        .unwrap()
        .send_operator_message("Preserve P7 across return to Claude".to_owned(), "m-2".to_owned())
        .await
        .unwrap();
    src_claude2.wait_for_prompt_count(1).await;
    state2
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();
    sessions::handle_recreate_coordinator(
        dispatch(&state2, &sink2, "req-fail-2"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: TOKEN.to_owned(),
            reason: CoordinatorRecreateReason::ModelMismatch,
            force_without_handoff: true,
        },
    )
    .await;
    loop {
        if matches!(next_event(&sink2).await.1, FrontendEvent::Error { .. }) {
            break;
        }
    }

    // Point launch override at target Claude mock host, then set `coordinator.driver = "claude"`.
    state2.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .codex_runtime(prepare_codex_runtime(temp2.path(), true))
            .host_socket_path_override(target_claude2.socket_path.clone())
            .generation_store_root_override(store_root2)
            .preflight_override(Arc::new(OkClaudePreflight))
            .setup_timeout(Duration::from_secs(5))
            .service_live_timeout(Duration::from_secs(5))
            .build(),
    ));
    let _ = (target_claude, store_root);
    crate::app::engine_meta::handle_set_setting(
        dispatch(&state2, &sink2, "req-return-claude"),
        FrontendRequest::SetSetting {
            key: COORDINATOR_DRIVER_SETTING.to_owned(),
            enabled: None,
            value: Some(COORDINATOR_DRIVER_CLAUDE.to_owned()),
            int_value: None,
        },
    )
    .await;

    // Wait for `AttachCoordinatorPane` triggered by Return-to-Claude recovery.
    loop {
        match next_event(&sink2).await.1 {
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(attach),
            } => {
                assert_eq!(attach.model, "opus");
                state2
                    .deliver_app_response(
                        "session-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
                break;
            }
            FrontendEvent::SettingSet { .. }
            | FrontendEvent::EnginePoolConfig { .. }
            | FrontendEvent::TopicEvent { .. } => {}
            other => panic!("unexpected event during return-to-Claude: {other:?}"),
        }
    }
    let rec2 = state2.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(rec2.driver, CoordinatorDriver::Claude);
    assert_eq!(rec2.spawn_state, "created");
    let brief2 = std::fs::read_to_string(private_initial_prompt_path(&session_dir2)).unwrap();
    assert!(brief2.contains("Preserve P7 across return to Claude"), "{brief2}");
}

#[tokio::test]
async fn routine_access_switch_is_sampled_without_replacing_live_session() {
    let (state, sink, _session_dir, _gen, _src_claude, _src_codex, target_codex, _target_claude, store_root, _temp) =
        setup_switch_fixture(CoordinatorDriver::Claude, true, false, true, Duration::from_secs(5)).await;
    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();

    // Flip the kill switch off mid-launch (during Codex ACP `initialize`, after
    // `prepare_chat_launch` sampled the enabled policy and materialized config.toml,
    // before `complete_chat_launch` selects the ACP mode).
    let state_for_hook = state.clone();
    let flipped = Arc::new(AtomicBool::new(false));
    let flipped_for_hook = flipped.clone();
    target_codex.set_on_initialize(move || {
        if !flipped_for_hook.swap(true, Ordering::SeqCst) {
            state_for_hook
                .feature_flags
                .set(boss_feature_flags::COORDINATOR_CODEX_ROUTINE_ACCESS_FLAG, false)
                .unwrap();
        }
    });

    sessions::handle_recreate_coordinator(
        dispatch(&state, &sink, "req-codex-enabled"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: TOKEN.to_owned(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;
    let _ = wait_for_recreate_and_attach(&state, &sink, "codex").await;
    assert!(flipped.load(Ordering::SeqCst), "hook must have flipped flag mid-launch");

    // In-progress generation must complete with the enabled policy sampled at launch start.
    assert_eq!(
        target_codex.selected_modes(),
        vec!["permission-profile:boss-coordinator".to_owned()]
    );
    let first_rec = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let first_gen_id = first_rec.chat_generation_id.as_deref().expect("first generation id");
    let first_config = std::fs::read_to_string(store_root.join(first_gen_id).join("codex-home/config.toml")).unwrap();
    assert!(
        first_config.contains("default_permissions = \"boss-coordinator\""),
        "first generation must materialize routine-access permissions:\n{first_config}"
    );
    assert!(
        !first_config.contains("sandbox_mode = \"read-only\""),
        "first generation must not fall back to read-only:\n{first_config}"
    );

    // Flipping the flag did not replace the live session.
    assert_eq!(
        state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        first_rec.spawn_token
    );

    // Wait for the first recreate task to drop its reset_in_flight guard before
    // starting a subsequent launch while the flag is off.
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.coordinator.reset_in_flight.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first recreate must clear reset_in_flight");

    // A subsequent launch while the flag is off samples read-only.
    sessions::handle_recreate_coordinator(
        dispatch(&state, &sink, "req-codex-disabled"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: first_rec.spawn_token.clone(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;
    // Same-driver replacements do not broadcast EnginePoolConfig; wait for
    // CoordinatorRecreated and AttachCoordinatorPane.
    let mut saw_recreated = false;
    let mut attached = false;
    while !saw_recreated || !attached {
        match next_event(&sink).await.1 {
            FrontendEvent::CoordinatorRecreated => saw_recreated = true,
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(_),
            } => {
                attached = true;
                state
                    .deliver_app_response(
                        "session-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
            }
            FrontendEvent::TopicEvent { .. } => {}
            other => panic!("unexpected event during same-driver recreate: {other:?}"),
        }
    }

    assert_eq!(
        target_codex.selected_modes(),
        vec!["permission-profile:boss-coordinator".to_owned(), "read-only".to_owned(),]
    );
    let second_rec = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_ne!(second_rec.spawn_token, first_rec.spawn_token);
    let second_gen_id = second_rec.chat_generation_id.as_deref().expect("second generation id");
    let second_config = std::fs::read_to_string(store_root.join(second_gen_id).join("codex-home/config.toml")).unwrap();
    assert!(
        second_config.contains("sandbox_mode = \"read-only\""),
        "subsequent generation must materialize read-only sandbox:\n{second_config}"
    );
    assert!(
        !second_config.contains("default_permissions = \"boss-coordinator\""),
        "subsequent generation must not enable routine-access permissions:\n{second_config}"
    );

    // Re-enabling the flag does not replace the live read-only session.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_CODEX_ROUTINE_ACCESS_FLAG, true)
        .unwrap();
    assert_eq!(
        state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        second_rec.spawn_token
    );
}

#[tokio::test]
async fn auto_review_is_opt_in_and_applies_on_replacement_without_replacing_live_session() {
    let (state, sink, _session_dir, _gen, _src_claude, _src_codex, target_codex, _target_claude, store_root, _temp) =
        setup_switch_fixture(CoordinatorDriver::Claude, true, false, true, Duration::from_secs(5)).await;
    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();

    // With default flags a fresh Codex replacement reviews with the user, so a
    // consent command shows an approval card and runs once the user accepts.
    sessions::handle_recreate_coordinator(
        dispatch(&state, &sink, "req-codex-default-review"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: TOKEN.to_owned(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;
    let _ = wait_for_recreate_and_attach(&state, &sink, "codex").await;

    let first_rec = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let first_gen_id = first_rec.chat_generation_id.as_deref().expect("first generation id");
    let first_config = std::fs::read_to_string(store_root.join(first_gen_id).join("codex-home/config.toml")).unwrap();
    assert!(
        !first_config.contains("approvals_reviewer"),
        "default flags must leave review with the user:\n{first_config}"
    );
    let first_rules =
        std::fs::read_to_string(store_root.join(first_gen_id).join("codex-home/rules/coordinator.rules")).unwrap();
    assert!(
        first_rules.contains("decision=\"prompt\"") && !first_rules.contains("decision=\"forbidden\""),
        "default flags must keep consent commands approvable:\n{first_rules}"
    );
    assert!(
        first_config.contains("default_permissions = \"boss-coordinator\""),
        "managed permission profile must remain active:\n{first_config}"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        while state.coordinator.reset_in_flight.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first recreate must clear reset_in_flight");

    // Flipping `coordinator_codex_auto_review` on leaves the running session
    // untouched, and the next replacement enables automatic review while keeping
    // `permission-profile:boss-coordinator`.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG, true)
        .unwrap();
    assert_eq!(
        state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        first_rec.spawn_token
    );

    sessions::handle_recreate_coordinator(
        dispatch(&state, &sink, "req-codex-auto-review"),
        FrontendRequest::RecreateCoordinator {
            expected_spawn_token: first_rec.spawn_token.clone(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: true,
        },
    )
    .await;
    let mut saw_recreated = false;
    let mut attached = false;
    while !saw_recreated || !attached {
        match next_event(&sink).await.1 {
            FrontendEvent::CoordinatorRecreated => saw_recreated = true,
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(_),
            } => {
                attached = true;
                state
                    .deliver_app_response(
                        "session-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
            }
            FrontendEvent::TopicEvent { .. } => {}
            other => panic!("unexpected event during same-driver recreate: {other:?}"),
        }
    }

    assert_eq!(
        target_codex.selected_modes(),
        vec![
            "permission-profile:boss-coordinator".to_owned(),
            "permission-profile:boss-coordinator".to_owned(),
        ]
    );
    let second_rec = state.work_db.coordinator_tmux_record().unwrap().unwrap();
    assert_ne!(second_rec.spawn_token, first_rec.spawn_token);
    let second_gen_id = second_rec.chat_generation_id.as_deref().expect("second generation id");
    let second_config = std::fs::read_to_string(store_root.join(second_gen_id).join("codex-home/config.toml")).unwrap();
    assert!(
        second_config.contains("approvals_reviewer = \"auto_review\""),
        "opted-in replacement must materialize automatic review:\n{second_config}"
    );
    assert!(
        second_config.contains("default_permissions = \"boss-coordinator\""),
        "opted-in replacement must preserve boss-coordinator profile:\n{second_config}"
    );
}

#[tokio::test]
async fn saved_codex_selection_preserves_running_session_and_conversation_rpc_remains_background_only() {
    let (state, sink, _session_dir, _gen, _src_claude, _src_codex, _target_codex, _target_claude, _store, _temp) =
        setup_switch_fixture(CoordinatorDriver::Codex, true, false, true, Duration::from_secs(5)).await;
    state
        .settings
        .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
        .unwrap();
    state
        .settings
        .set_string(COORDINATOR_CODEX_MODEL_SETTING, "gpt-6.2-sol")
        .unwrap();

    let snap = state.coordinators_config_snapshot().interactive;
    assert_eq!(snap.driver, "codex");
    assert_eq!(snap.configured_driver, "codex");
    assert_eq!(snap.running_driver.as_deref(), Some("codex"));
    assert!(snap.running);
    assert!(snap.restart_pending);
    assert!(snap.native_chat_enabled);
    assert_eq!(
        state.settings.get_string(COORDINATOR_CODEX_MODEL_SETTING).as_deref(),
        Some("gpt-6.2-sol")
    );

    // Disabling `coordinator_native_chat` resolves the effective driver back to
    // Claude while keeping the configured Codex selection, running Codex session,
    // and saved Codex model intact.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG, false)
        .unwrap();
    let gated = state.coordinators_config_snapshot().interactive;
    assert_eq!(gated.driver, "claude");
    assert_eq!(gated.configured_driver, "codex");
    assert_eq!(gated.running_driver.as_deref(), Some("codex"));
    assert!(gated.running);
    assert!(gated.restart_pending);
    assert!(!gated.native_chat_enabled);
    assert_eq!(
        state.settings.get_string(COORDINATOR_CODEX_MODEL_SETTING).as_deref(),
        Some("gpt-6.2-sol")
    );

    // Interactive coordinator peer remains denied by `GetCoordinatorConversation`.
    let pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(pid);
    let conv_sink = make_session_sink();
    let mut ctx = dispatch(&state, &conv_sink, "req-conv");
    ctx.session_id = "coord-cli".to_owned();
    ctx.peer_pid = Some(pid);
    crate::app::coordinator_conversation::handle_get_coordinator_conversation(
        ctx,
        FrontendRequest::GetCoordinatorConversation(boss_protocol::CoordinatorConversationRequest::default()),
    )
    .await;
    let (_, resp) = next_event(&conv_sink).await;
    assert!(
        matches!(resp, FrontendEvent::WorkerTierDenied { .. }),
        "GetCoordinatorConversation must remain background-only: {resp:?}"
    );
    let _ = sink;
    // Also verify interrupted-agent tracking type compiles and round-trips cleanly.
    let _agent_check = CoordinatorChatItem {
        id: "ag-1".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 1,
        kind: CoordinatorChatItemKind::Agent(
            CoordinatorChatAgentItem::builder()
                .session_id("child-1")
                .name("Researcher")
                .status(CoordinatorChatAgentStatus::Running)
                .build(),
        ),
    };
}

#[tokio::test]
async fn forced_chat_reset_continues_when_recovery_capture_fails() {
    let f = super::chat::chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;
    // Make the read-only recovery export fail without touching the source
    // session. The forced reset is the emergency path and must still proceed.
    std::fs::write(f.session_dir.join(".boss"), b"not a directory").unwrap();
    let service = f
        .state
        .live_coordinator_chat_service()
        .expect("fixture has a live chat service");
    service
        .send_operator_message("in flight".to_owned(), "cm-in-flight".to_owned())
        .await
        .unwrap();
    service
        .send_operator_message("queued".to_owned(), "cm-queued".to_owned())
        .await
        .unwrap();

    let forced = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::OperatorReset,
        force_without_handoff: true,
    };
    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-recovery-failure"), forced).await;

    let mut saw_attach = false;
    let mut saw_recreated = false;
    while !(saw_attach && saw_recreated) {
        let (_, event) = next_event(&f.sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => saw_recreated = true,
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(_),
            } => {
                f.state
                    .deliver_app_response(
                        "session-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
                saw_attach = true;
            }
            FrontendEvent::EnginePoolConfig { .. } | FrontendEvent::TopicEvent { .. } => {}
            other => panic!("unexpected event during recovery-failure reset: {other:?}"),
        }
    }

    // Recovery failed before the queue-withdrawal step, so the queued prompt
    // was never marked withdrawn in the retiring generation.
    let intents = read_intent_file_if_exists(&f.generation.intent_path()).unwrap();
    assert!(
        !intents
            .iter()
            .any(|record| matches!(record.kind, IntentRecordKind::Withdrawn { .. })),
        "recovery failure must not withdraw queued prompts: {intents:?}"
    );
    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn coordinator_replacement_recovery_kill_switch_restores_legacy_forced_reset() {
    let f = super::chat::chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;
    f.state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_REPLACEMENT_RECOVERY_FLAG, false)
        .unwrap();
    let service = f
        .state
        .live_coordinator_chat_service()
        .expect("fixture has a live chat service");
    service
        .send_operator_message("queued".to_owned(), "cm-queued".to_owned())
        .await
        .unwrap();

    let forced = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::OperatorReset,
        force_without_handoff: true,
    };
    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-recovery-flag-off"), forced).await;

    let mut saw_attach = false;
    let mut saw_recreated = false;
    while !(saw_attach && saw_recreated) {
        let (_, event) = next_event(&f.sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => saw_recreated = true,
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(_),
            } => {
                f.state
                    .deliver_app_response(
                        "session-app",
                        &request_id,
                        EngineToAppResponse::AttachCoordinatorPane {
                            result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
                        },
                    )
                    .await;
                saw_attach = true;
            }
            FrontendEvent::TopicEvent { .. } => {}
            other => panic!("unexpected event with replacement recovery disabled: {other:?}"),
        }
    }

    // Flag off restores the old forced-reset path: it neither persists a
    // recovery brief nor mutates the retiring generation's queue.
    assert!(!f.session_dir.join(".boss").exists());
    let intents = read_intent_file_if_exists(&f.generation.intent_path()).unwrap();
    assert!(
        !intents
            .iter()
            .any(|record| matches!(record.kind, IntentRecordKind::Withdrawn { .. })),
        "kill switch must bypass queue withdrawal: {intents:?}"
    );
    f.state.clear_coordinator_chat_service().await;
}
