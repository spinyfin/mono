use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_engine_coordinator_chat::{
    ChatService, Direction, GenerationStore, HostEndpoint, RetentionPolicy, ServiceTuning, WireRecord,
    read_intent_file_if_exists,
};
use boss_protocol::{
    CoordinatorBackend, CoordinatorChatAuthState, CoordinatorChatConnectionPhase, CoordinatorRecreateReason,
};
use boss_tmux::{CommandOutput, CommandRunner, Tmux};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

use super::super::{
    COORDINATOR_SESSION_NAME, ClaudeVersionProbe, CoordinatorSpawn, CoordinatorSupervisorOutcome,
    ensure_for_attach_with_chat, recreate_after_confirmation_with_chat, restart_if_dead_with_chat,
};
use super::{
    ChatHealth, ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult, ChatReplacementCause,
    ChatReplacementObserver, build_agent_host_launch_command, build_initialize_request, build_session_new_request,
    chat_generation_store_root, chat_host_socket_path, initialize_acp_session, inspect_chat_health, parse_semver,
    private_initial_prompt_path, prune_generations_after_with_policy, reject_claude_temp_session_dir,
    validate_initialize_result, validate_session_new_result,
};
use crate::work::{CoordinatorDriver, WorkDb};

struct StaticPreflight(Result<ChatPreflightResult, String>);

#[async_trait::async_trait]
impl ChatPreflightProbe for StaticPreflight {
    async fn check(&self, _adapter_cmd: Option<&[String]>) -> anyhow::Result<ChatPreflightResult> {
        match &self.0 {
            Ok(result) => Ok(result.clone()),
            Err(msg) => anyhow::bail!("{msg}"),
        }
    }
}

struct RecordingObserver(Mutex<Vec<ChatReplacementCause>>);

#[async_trait::async_trait]
impl ChatReplacementObserver for RecordingObserver {
    async fn replacing(&self, cause: ChatReplacementCause) {
        self.0.lock().unwrap().push(cause);
    }
}

struct NoneProbe;

#[async_trait::async_trait]
impl ClaudeVersionProbe for NoneProbe {
    async fn probe(&self) -> Option<String> {
        None
    }
}

/// Minimal in-process mock of `boss-agent-host`'s Unix socket wire protocol:
/// journals every client/agent line in memory (and optionally into a wire file
/// on disk), serves `Handshake` with replay + takeover boundary, and delegates
/// incoming client JSON-RPC requests to a scripted responder.
struct MockHostServer {
    socket_path: PathBuf,
    recorded_client_lines: Arc<Mutex<Vec<Value>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockHostServer {
    fn start(
        dir: &Path,
        wire_path: Option<PathBuf>,
        responder: impl Fn(&Value, &mut Vec<Value>) + Send + Sync + 'static,
    ) -> Self {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = dir.join("host.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let recorded_client_lines = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded_client_lines.clone();
        let responder = Arc::new(responder);
        let journal: Arc<Mutex<Vec<WireRecord>>> = Arc::new(Mutex::new(Vec::new()));

        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut handshake_line = String::new();
                if reader.read_line(&mut handshake_line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let handshake: Value = serde_json::from_str(handshake_line.trim()).unwrap();
                let replay_from = handshake["replay_from"].as_u64().unwrap_or(1);
                let takeover = handshake["takeover"].as_bool().unwrap_or(false);

                let existing: Vec<WireRecord> = journal
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.seq >= replay_from)
                    .cloned()
                    .collect();
                for rec in existing {
                    let line = format!("{}\n", serde_json::to_string(&rec).unwrap());
                    if write_half.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                }
                if takeover {
                    let boundary = "{\"takeover_boundary\":true}\n";
                    if write_half.write_all(boundary.as_bytes()).await.is_err() {
                        continue;
                    }
                }

                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim().to_owned();
                    line.clear();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let parsed: Value = serde_json::from_str(&trimmed).unwrap();
                    recorded_clone.lock().unwrap().push(parsed.clone());

                    let mut replies = Vec::new();
                    responder(&parsed, &mut replies);

                    let mut to_send = Vec::new();
                    {
                        let mut guard = journal.lock().unwrap();
                        let next_seq = guard.last().map_or(1, |r| r.seq + 1);
                        let client_rec = WireRecord {
                            seq: next_seq,
                            ts_ms: 1000,
                            dir: Direction::ToAgent,
                            line: trimmed,
                            invalid: None,
                        };
                        guard.push(client_rec.clone());
                        to_send.push(client_rec);
                        for reply in replies {
                            let seq = guard.last().map_or(1, |r| r.seq + 1);
                            let agent_rec = WireRecord {
                                seq,
                                ts_ms: 1001,
                                dir: Direction::FromAgent,
                                line: reply.to_string(),
                                invalid: None,
                            };
                            guard.push(agent_rec.clone());
                            to_send.push(agent_rec);
                        }
                        if let Some(path) = &wire_path {
                            let mut file_text = String::new();
                            for rec in guard.iter() {
                                file_text.push_str(&serde_json::to_string(rec).unwrap());
                                file_text.push('\n');
                            }
                            let _ = std::fs::write(path, file_text);
                        }
                    }

                    let mut broken = false;
                    for rec in to_send {
                        let out = format!("{}\n", serde_json::to_string(&rec).unwrap());
                        if write_half.write_all(out.as_bytes()).await.is_err() {
                            broken = true;
                            break;
                        }
                    }
                    if broken {
                        break;
                    }
                }
            }
        });

        Self {
            socket_path,
            recorded_client_lines,
            handle,
        }
    }

    fn client_lines(&self) -> Vec<Value> {
        self.recorded_client_lines.lock().unwrap().clone()
    }
}

impl Drop for MockHostServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn happy_acp_responder(request: &Value, replies: &mut Vec<Value>) {
    let id = request["id"].clone();
    match request["method"].as_str() {
        Some("initialize") => {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": {
                        "name": "@agentclientprotocol/claude-agent-acp",
                        "version": "0.110.0",
                    },
                    "_meta": {
                        "jetbrains": {
                            "air": {
                                "version": 1,
                                "capabilities": ["asyncTasks", "backgroundSubagents", "nativeSubagentSessions"],
                            }
                        }
                    }
                }
            }));
        }
        Some("session/new") => {
            // Respect allowDangerouslySkipPermissions: false by omitting bypassPermissions.
            let allow_bypass = request
                .pointer("/params/_meta/claudeCode/options/allowDangerouslySkipPermissions")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut modes = vec![
                json!({"id": "default", "name": "Default"}),
                json!({"id": "auto", "name": "Auto"}),
            ];
            if allow_bypass {
                modes.push(json!({"id": "bypassPermissions", "name": "Bypass"}));
            }
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "sessionId": "sess-chat-1",
                    "modes": {
                        "currentModeId": "default",
                        "availableModes": modes,
                    }
                }
            }));
        }
        Some("session/set_config_option") => {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "configOptions": [
                        {"id": "model", "currentValue": request["params"]["value"]}
                    ]
                }
            }));
        }
        Some("session/set_mode") => {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            }));
        }
        Some("session/prompt") => {
            replies.push(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-chat-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Brief received."},
                        "messageId": "msg-brief-1",
                    }
                }
            }));
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"stopReason": "end_turn"}
            }));
        }
        _ => {}
    }
}

#[tokio::test]
async fn adoption_rejects_interrupted_model_and_mode_setup_before_queueing_brief() {
    for interrupted_method in ["session/set_config_option", "session/set_mode"] {
        let temp = tempfile::tempdir().unwrap();
        let generation = super::create_generation(temp.path().join("store")).unwrap();
        let socket_dir = temp.path().join("sock");
        std::fs::create_dir(&socket_dir).unwrap();
        let server = MockHostServer::start(&socket_dir, Some(generation.wire_path()), move |request, replies| {
            if request["method"].as_str() != Some(interrupted_method) {
                happy_acp_responder(request, replies);
            }
        });
        let endpoint = HostEndpoint {
            socket_path: server.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        };
        initialize_acp_session(&endpoint, temp.path(), "opus", None, Duration::from_secs(2))
            .await
            .expect_err("setup must stop at the interrupted RPC");
        let journal = std::fs::read_to_string(generation.wire_path()).unwrap();
        assert!(journal.contains("session/new"));
        let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_backend(
            COORDINATOR_SESSION_NAME,
            "pending-token",
            "opus",
            None,
            CoordinatorBackend::Chat,
            (Some(generation.id()), None, Some("first_creation")),
        )
        .unwrap();
        let record = db.coordinator_tmux_record().unwrap().unwrap();
        let fake = Arc::new(ChatFakeTmux::new(
            vec![COORDINATOR_SESSION_NAME],
            Some("pending-token"),
            "0",
        ));
        let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", fake, boss_tmux::TEST_SOCKET_PATH).unwrap();
        let context = ChatLaunchContext::builder()
            .generation_store_root_override(temp.path().join("store"))
            .host_socket_path_override(server.socket_path.clone())
            .build();
        let error = super::adopt_chat_session(&db, &tmux, &record, temp.path(), Some(&context))
            .await
            .err()
            .expect("incomplete setup must refuse adoption");
        assert!(error.to_string().contains("setup was interrupted"), "{error:#}");
        assert!(
            read_intent_file_if_exists(&generation.intent_path())
                .unwrap()
                .is_empty()
        );
        assert_eq!(db.coordinator_tmux_record().unwrap().unwrap().spawn_state, "intended");
        assert!(
            !server
                .client_lines()
                .iter()
                .any(|line| line["method"] == "session/prompt")
        );
    }
}

#[test]
fn setup_authentication_errors_use_the_reducer_classifier_and_retain_typed_state() {
    for (code, message, expected) in [
        (-32000, "sign in", true),
        (-32603, "Authentication required", true),
        (-32603, "login required", true),
        (-32603, "login history file missing", false),
    ] {
        let error = super::format_rpc_error(&json!({"code": code, "message": message})).context("session/new");
        assert_eq!(
            super::failure_auth_state(&error) == boss_protocol::CoordinatorChatAuthState::Unauthenticated,
            expected
        );
    }
}

/// Minimal fake tmux runner whose `pane_pid` reports the current process PID so
/// `HostConnection`'s `LOCAL_PEERPID`/`SO_PEERCRED` check matches our in-process
/// `MockHostServer`.
struct ChatFakeTmux {
    state: Mutex<ChatFakeTmuxState>,
}

struct ChatFakeTmuxState {
    sessions: Vec<String>,
    token: Option<String>,
    pane_dead: String,
    calls: Vec<Vec<String>>,
}

impl ChatFakeTmux {
    fn new(sessions: Vec<&str>, token: Option<&str>, pane_dead: &str) -> Self {
        Self {
            state: Mutex::new(ChatFakeTmuxState {
                sessions: sessions.into_iter().map(str::to_owned).collect(),
                token: token.map(str::to_owned),
                pane_dead: pane_dead.to_owned(),
                calls: Vec::new(),
            }),
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().calls.clone()
    }
}

#[async_trait::async_trait]
impl CommandRunner for ChatFakeTmux {
    async fn run(&self, _: &Path, args: &[OsString], _: Option<&Path>) -> std::io::Result<CommandOutput> {
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let mut state = self.state.lock().unwrap();
        state.calls.push(args.clone());
        let stdout = match args.get(2).map(String::as_str) {
            Some("list-sessions") => state
                .sessions
                .iter()
                .map(|s| format!("{s}\t"))
                .collect::<Vec<_>>()
                .join("\n"),
            Some("show-environment") => state
                .token
                .as_ref()
                .map(|t| format!("BOSS_SPAWN_TOKEN={t}\n"))
                .unwrap_or_default(),
            Some("display-message") => match args.last().map(String::as_str) {
                Some("#{pane_pid}") => format!("{}\n", std::process::id()),
                Some("#{pane_id}") => "%9\n".to_owned(),
                _ => format!("{}\n", state.pane_dead),
            },
            Some("new-session") => {
                if !state.sessions.iter().any(|s| s == COORDINATOR_SESSION_NAME) {
                    state.sessions.push(COORDINATOR_SESSION_NAME.to_owned());
                }
                if let Some(tok) = args
                    .windows(2)
                    .find_map(|p| (p[0] == "-e").then(|| p[1].strip_prefix("BOSS_SPAWN_TOKEN=")).flatten())
                {
                    state.token = Some(tok.to_owned());
                }
                state.pane_dead = "0".to_owned();
                String::new()
            }
            Some("if-shell") => {
                state.sessions.retain(|s| s != COORDINATOR_SESSION_NAME);
                state.token = None;
                String::new()
            }
            _ => String::new(),
        };
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }

    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        _: &[u8],
    ) -> std::io::Result<CommandOutput> {
        self.run(program, args, cwd).await
    }
}

fn design_docs_for_test(dir: &Path) -> Arc<boss_engine_design_docs::DesignDocsService> {
    Arc::new(boss_engine_design_docs::DesignDocsService::new(dir.join("docs-cache")))
}

fn sample_preflight() -> ChatPreflightResult {
    ChatPreflightResult {
        agent_host_bin: PathBuf::from("/opt/boss/bin/boss-agent-host"),
        adapter_program: PathBuf::from("/opt/node/bin/claude-agent-acp"),
        adapter_args: vec!["--stdio".to_owned()],
        claude_bin: PathBuf::from("/opt/claude/bin/claude"),
        claude_version: Some("2.1.240".to_owned()),
    }
}

#[test]
fn rejects_claude_temp_session_directories_without_relocating() {
    for forbidden in [
        Path::new("/private/tmp/claude-501/boss-session"),
        Path::new("/tmp/claude-501/boss-session"),
        Path::new("/private/tmp/claude-0/nested/dir"),
    ] {
        let err = reject_claude_temp_session_dir(forbidden).unwrap_err();
        assert!(
            err.to_string().contains("CLAUDE.md"),
            "error for {} must explain why Claude temp roots are rejected: {err:#}",
            forbidden.display()
        );
    }

    for allowed in [
        Path::new("/tmp/boss-coordinator-session"),
        Path::new("/private/tmp/boss-test-123/session"),
        Path::new("/Users/example/Library/Application Support/Boss/boss-session"),
        Path::new("/tmp/claude-not-a-uid/session"),
    ] {
        reject_claude_temp_session_dir(allowed)
            .unwrap_or_else(|err| panic!("expected {} to be allowed, got {err:#}", allowed.display()));
    }
}

#[test]
fn derives_isolated_host_socket_and_store_paths_beside_tmux_socket() {
    let prod_tmux = Path::new("/Users/alice/Library/Application Support/Boss/tmux.sock");
    assert_eq!(
        chat_host_socket_path(prod_tmux).unwrap(),
        Path::new("/Users/alice/Library/Application Support/Boss/chat/host.sock")
    );
    assert_eq!(
        chat_generation_store_root(prod_tmux).unwrap(),
        Path::new("/Users/alice/Library/Application Support/Boss/coordinator-chat")
    );

    let fixture_tmux = Path::new("/tmp/boss-test-1234.tmux.sock");
    assert_eq!(
        chat_host_socket_path(fixture_tmux).unwrap(),
        Path::new("/tmp/boss-test-1234.chat/host.sock")
    );
    assert_eq!(
        chat_generation_store_root(fixture_tmux).unwrap(),
        Path::new("/tmp/boss-test-1234.coordinator-chat")
    );
}

#[test]
fn semver_parsing_and_initialize_validation_enforce_min_version_and_air_capabilities() {
    assert_eq!(parse_semver("0.110.0"), Some((0, 110, 0)));
    assert_eq!(parse_semver("v0.111.2-beta.1"), Some((0, 111, 2)));
    assert_eq!(parse_semver("not-a-version"), None);

    let valid = json!({
        "protocolVersion": 1,
        "agentInfo": {"name": "@agentclientprotocol/claude-agent-acp", "version": "0.110.0"},
        "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": ["backgroundSubagents", "asyncTasks", "nativeSubagentSessions"]}}}
    });
    let info = validate_initialize_result(&valid).unwrap();
    assert_eq!(info.agent_version, "0.110.0");

    let too_old = json!({
        "protocolVersion": 1,
        "agentInfo": {"name": "adapter", "version": "0.109.9"},
        "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": ["backgroundSubagents", "asyncTasks", "nativeSubagentSessions"]}}}
    });
    let err = validate_initialize_result(&too_old).unwrap_err();
    assert!(err.to_string().contains("0.110.0"), "{err:#}");

    let missing_cap = json!({
        "protocolVersion": 1,
        "agentInfo": {"name": "adapter", "version": "0.110.0"},
        "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": ["backgroundSubagents"]}}}
    });
    let err = validate_initialize_result(&missing_cap).unwrap_err();
    assert!(err.to_string().contains("asyncTasks"), "{err:#}");

    let missing_air = json!({
        "protocolVersion": 1,
        "agentInfo": {"name": "adapter", "version": "0.110.0"},
    });
    assert!(validate_initialize_result(&missing_air).is_err());
}

#[test]
fn initialize_and_session_new_requests_match_spike_wire_contract() {
    let init = build_initialize_request(1);
    assert_eq!(init["params"]["protocolVersion"], 1);
    assert_eq!(init["params"]["clientCapabilities"]["fs"]["readTextFile"], false);
    assert_eq!(init["params"]["clientCapabilities"]["fs"]["writeTextFile"], false);
    assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);
    assert_eq!(
        init["params"]["clientCapabilities"]["_meta"]["jetbrains"]["air"]["version"],
        1
    );
    assert_eq!(
        init["params"]["clientCapabilities"]["_meta"]["jetbrains"]["air"]["capabilities"],
        json!(["backgroundSubagents", "asyncTasks", "nativeSubagentSessions"])
    );

    let new_req = build_session_new_request(2, Path::new("/tmp/boss-session"), None).unwrap();
    assert_eq!(new_req["params"]["cwd"], "/tmp/boss-session");
    assert_eq!(new_req["params"]["mcpServers"], json!([]));
    let opts = &new_req["params"]["_meta"]["claudeCode"]["options"];
    assert_eq!(opts["settingSources"], json!(["user", "project", "local"]));
    assert_eq!(opts["allowDangerouslySkipPermissions"], false);
    assert_eq!(opts["settings"], json!({"crossSessionInbound": "accept"}));
}

#[test]
fn session_new_validation_rejects_offered_bypass_permissions_mode() {
    let offered_bypass = json!({
        "sessionId": "sess-1",
        "modes": {
            "currentModeId": "auto",
            "availableModes": [
                {"id": "auto", "name": "Auto"},
                {"id": "bypassPermissions", "name": "Bypass"},
            ]
        }
    });
    let err = validate_session_new_result(&offered_bypass).unwrap_err();
    assert!(err.to_string().contains("bypassPermissions"), "{err:#}");

    let safe = json!({
        "sessionId": "sess-1",
        "modes": {
            "currentModeId": "auto",
            "availableModes": [
                {"id": "default", "name": "Default"},
                {"id": "auto", "name": "Auto"},
            ]
        }
    });
    let info = validate_session_new_result(&safe).unwrap();
    assert_eq!(info.session_id, "sess-1");
    assert!(!info.available_modes.iter().any(|m| m == "bypassPermissions"));
}

#[test]
fn launch_command_unsets_api_key_exports_claude_executable_and_execs_host() {
    let cmd = build_agent_host_launch_command(
        &sample_preflight(),
        Path::new("/tmp/boss.chat/host.sock"),
        Path::new("/tmp/boss.coordinator-chat/gen1/wire.jsonl"),
    );
    assert!(cmd.contains("unset ANTHROPIC_API_KEY"), "{cmd}");
    assert!(cmd.contains("CLAUDE_CODE_EXECUTABLE='/opt/claude/bin/claude'"), "{cmd}");
    assert!(
        cmd.contains(
            "exec '/opt/boss/bin/boss-agent-host' '--socket' '/tmp/boss.chat/host.sock' '--journal' '/tmp/boss.coordinator-chat/gen1/wire.jsonl' '--' '/opt/node/bin/claude-agent-acp' '--stdio'"
        ),
        "{cmd}"
    );
}

#[tokio::test]
async fn acp_setup_handshake_runs_initialize_new_model_and_mode_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHostServer::start(dir.path(), None, happy_acp_responder);
    let endpoint = HostEndpoint {
        socket_path: server.socket_path.clone(),
        peer_pid: i32::try_from(std::process::id()).unwrap(),
    };
    let (adapter_info, session_info) = initialize_acp_session(
        &endpoint,
        Path::new("/tmp/boss-session"),
        "opus",
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(adapter_info.agent_version, "0.110.0");
    assert_eq!(session_info.session_id, "sess-chat-1");
    assert!(!session_info.available_modes.iter().any(|m| m == "bypassPermissions"));

    let sent = server.client_lines();
    let methods: Vec<&str> = sent.iter().filter_map(|v| v["method"].as_str()).collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/set_mode",
        ]
    );
    assert_eq!(sent[2]["params"]["configId"], "model");
    assert_eq!(sent[2]["params"]["value"], "opus");
    assert_eq!(sent[3]["params"]["modeId"], "auto");
}

#[tokio::test]
async fn acp_setup_surfaces_login_required_from_session_new() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockHostServer::start(dir.path(), None, |request, replies| {
        if request["method"].as_str() == Some("session/new") {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": -32000, "message": "Authentication required: please run claude login"}
            }));
        } else {
            happy_acp_responder(request, replies);
        }
    });
    let endpoint = HostEndpoint {
        socket_path: server.socket_path.clone(),
        peer_pid: i32::try_from(std::process::id()).unwrap(),
    };
    let err = initialize_acp_session(
        &endpoint,
        Path::new("/tmp/boss-session"),
        "opus",
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("Claude login required"),
        "expected login-required error, got {err:#}"
    );
}

#[tokio::test]
async fn start_new_on_chat_backend_sets_up_session_queues_brief_and_adopts_on_restart() {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("CLAUDE.md"), "prompt v1").unwrap();
    let socket_dir = temp.path().join("sock");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let store_root = temp.path().join("store");

    let server = MockHostServer::start(&socket_dir, None, happy_acp_responder);
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let docs = design_docs_for_test(temp.path());

    let chat_ctx = ChatLaunchContext::builder()
        .host_socket_path_override(server.socket_path.clone())
        .generation_store_root_override(store_root.clone())
        .preflight_override(Arc::new(StaticPreflight(Ok(sample_preflight()))))
        .service_tuning(
            ServiceTuning::builder()
                .delta_publish_interval(Duration::from_millis(5))
                .build(),
        )
        .setup_timeout(Duration::from_secs(5))
        .service_live_timeout(Duration::from_secs(5))
        .build();

    let failed_ctx = ChatLaunchContext::builder()
        .preflight_override(Arc::new(StaticPreflight(Err("adapter missing".to_owned()))))
        .build();
    let failed_spawn = CoordinatorSpawn::builder()
        .work_db(&db)
        .tmux(&tmux)
        .create_tmux(&tmux)
        .model("opus")
        .working_directory(&session_dir)
        .version_probe(&NoneProbe)
        .design_docs(&docs)
        .backend(CoordinatorBackend::Chat)
        .chat(&failed_ctx)
        .build();
    // With no request on record the supervisor must never create a coordinator.
    assert!(matches!(
        restart_if_dead_with_chat(&failed_spawn, 0).await.unwrap(),
        CoordinatorSupervisorOutcome::Healthy
    ));
    ensure_for_attach_with_chat(&failed_spawn).await.unwrap_err();
    let mut failures = super::super::CoordinatorRestartFailures::default();
    for expected_failures in 1..=2 {
        let error = restart_if_dead_with_chat(&failed_spawn, 0).await.unwrap_err();
        assert!(format!("{error:#}").contains("adapter missing"));
        assert!(failures.record_failure().delay > Duration::ZERO);
        assert_eq!(failures.consecutive_failures(), expected_failures);
    }
    let started = match restart_if_dead_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
        0,
    )
    .await
    .unwrap()
    {
        CoordinatorSupervisorOutcome::Recreated(outcome) => outcome,
        other => panic!("expected recovery after preflight succeeds, got {other:?}"),
    };
    failures.record_success();

    assert_eq!(started.record.backend, CoordinatorBackend::Chat);
    assert_eq!(started.record.spawn_state, "created");
    let gen_id = started
        .record
        .chat_generation_id
        .clone()
        .expect("chat generation id must be persisted");
    let service = started.chat_service.expect("chat service must be returned");

    // Verify private brief was written with mode 0600 and queued in intent log.
    let brief_path = private_initial_prompt_path(&session_dir);
    assert_eq!(
        std::fs::metadata(&brief_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let recovered_brief = std::fs::read_to_string(&brief_path).unwrap();
    assert!(
        recovered_brief.contains("first coordinator session"),
        "retry after a failed first start must keep FirstCreation wording, got {recovered_brief}"
    );
    assert!(
        !recovered_brief.contains("tmux session no longer existed"),
        "retry must not describe a predecessor that never existed: {recovered_brief}"
    );
    let generation = GenerationStore::new(store_root.clone()).open(&gen_id).unwrap();
    let intents = read_intent_file_if_exists(&generation.intent_path()).unwrap();
    assert!(
        !intents.is_empty(),
        "session-start brief must be recorded in intent log"
    );

    // Wait briefly for the brief prompt to reach the mock host and complete.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let fetched = service.fetch(0).await.unwrap();
        if fetched.items.iter().any(|item| {
            matches!(
                &item.kind,
                boss_protocol::CoordinatorChatItemKind::Message(m) if m.text.contains("Brief received.")
            )
        }) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "brief prompt did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Verify the tmux launch command ran boss-agent-host (not terminal initial-prompt.py).
    let new_session_cmd = fake_tmux
        .calls()
        .into_iter()
        .find(|c| c.get(2).map(String::as_str) == Some("new-session"))
        .and_then(|c| c.last().cloned())
        .unwrap();
    assert!(new_session_cmd.contains("boss-agent-host"), "{new_session_cmd}");
    assert!(!new_session_cmd.contains("initial-prompt.py"), "{new_session_cmd}");

    // Simulate an engine restart: shut down the first ChatService while the host
    // and tmux session keep running, then adopt via restart_if_dead_with_chat.
    service.shutdown().await;
    let prompt_count_before_restart = server
        .client_lines()
        .iter()
        .filter(|v| v["method"].as_str() == Some("session/prompt"))
        .count();
    assert_eq!(prompt_count_before_restart, 1);

    std::fs::write(session_dir.join("CLAUDE.md"), "prompt v2").unwrap();
    let outcome = restart_if_dead_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .engine_prompt_render(true)
            .build(),
        0,
    )
    .await
    .unwrap();
    // Supervisor adoption re-renders the instructions before nudging.
    assert!(
        std::fs::read_to_string(session_dir.join("CLAUDE.md"))
            .unwrap()
            .starts_with("# The Boss\n")
    );
    let adopted = match outcome {
        CoordinatorSupervisorOutcome::AdoptedChat { record, chat_service } => {
            assert_eq!(record.spawn_token, started.record.spawn_token);
            assert_eq!(record.chat_generation_id.as_deref(), Some(gen_id.as_str()));
            chat_service
        }
        other => panic!("expected AdoptedChat on restart, got {other:?}"),
    };
    assert_eq!(inspect_chat_health(&adopted).await, ChatHealth::Healthy);
    // Adoption queues the changed-instructions nudge, but never duplicates the brief.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let prompt_count_after_restart = loop {
        let count = server
            .client_lines()
            .iter()
            .filter(|v| v["method"].as_str() == Some("session/prompt"))
            .count();
        if count >= 2 {
            break count;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "prompt-change nudge was not sent"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(prompt_count_after_restart, 2);
    assert!(
        server
            .client_lines()
            .iter()
            .any(|line| line.to_string().contains("Your coordinator instructions changed"))
    );
    assert_eq!(
        db.get_metadata(super::super::PROMPT_NUDGE_HASH_KEY).unwrap(),
        Some(super::super::hash_rendered_prompt(&session_dir).unwrap())
    );
    adopted.shutdown().await;
}

#[tokio::test]
async fn dead_claude_under_live_adapter_s16_marks_chat_unhealthy_and_supervisor_recreates() {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let socket_dir = temp.path().join("sock");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let store_root = temp.path().join("store");

    let fail_next_prompt = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_flag = fail_next_prompt.clone();
    let server = MockHostServer::start(&socket_dir, None, move |request, replies| {
        if request["method"].as_str() == Some("session/prompt")
            && fail_flag.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            // Spike S16: Claude Code process died under a live adapter (-32603).
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": -32603, "message": "Claude Code process exited unexpectedly"}
            }));
        } else {
            happy_acp_responder(request, replies);
        }
    });

    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let docs = design_docs_for_test(temp.path());

    let chat_ctx = ChatLaunchContext::builder()
        .host_socket_path_override(server.socket_path.clone())
        .generation_store_root_override(store_root.clone())
        .preflight_override(Arc::new(StaticPreflight(Ok(sample_preflight()))))
        .service_tuning(
            ServiceTuning::builder()
                .delta_publish_interval(Duration::from_millis(5))
                .build(),
        )
        .setup_timeout(Duration::from_secs(5))
        .service_live_timeout(Duration::from_secs(5))
        .build();

    let started = ensure_for_attach_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
    )
    .await
    .unwrap();
    let service = started.chat_service.unwrap();

    // Wait for reducer to observe the S16 prompt failure and transition phase -> Failed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let fetched = service.fetch(0).await.unwrap();
        if matches!(fetched.state.phase, CoordinatorChatConnectionPhase::Failed { .. }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "S16 error did not move phase to Failed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(matches!(
        inspect_chat_health(&service).await,
        ChatHealth::Unhealthy { .. }
    ));

    // Supervisor pass sees pane_dead == "0" (live adapter) but unhealthy chat service,
    // kills the old session by token, and recreates a fresh chat generation.
    let mut supervisor_ctx = chat_ctx.clone();
    supervisor_ctx.live_service = Some(service);
    let outcome = restart_if_dead_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&supervisor_ctx)
            .build(),
        0,
    )
    .await
    .unwrap();
    match outcome {
        CoordinatorSupervisorOutcome::Recreated(recreated) => {
            assert_ne!(recreated.record.spawn_token, started.record.spawn_token);
            assert_eq!(recreated.record.backend, CoordinatorBackend::Chat);
            assert_ne!(recreated.record.chat_generation_id, started.record.chat_generation_id);
            recreated.chat_service.unwrap().shutdown().await;
        }
        other => panic!("expected Recreated after S16 failure, got {other:?}"),
    }
    // Verify the old live pane was killed by token before new-session.
    assert!(
        fake_tmux
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("if-shell")),
        "supervisor must kill the live adapter pane by token on S16 failure"
    );
}

#[tokio::test]
async fn preflight_failure_errors_without_touching_tmux_or_falling_back_to_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let docs = design_docs_for_test(temp.path());

    let chat_ctx = ChatLaunchContext::builder()
        .preflight_override(Arc::new(StaticPreflight(Err(
            "ACP adapter `claude-agent-acp` not found".to_owned(),
        ))))
        .build();

    let err = ensure_for_attach_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("claude-agent-acp"), "{err:#}");
    assert!(
        fake_tmux.calls().is_empty(),
        "preflight failure must never spawn a terminal fallback"
    );
    let pending = db
        .coordinator_tmux_record()
        .unwrap()
        .expect("failed first start remains pending for supervisor retry");
    assert_eq!(pending.spawn_state, "intended");
    assert_eq!(pending.backend, CoordinatorBackend::Chat);
    assert!(pending.chat_generation_id.is_none());
}

#[tokio::test]
async fn preflight_failure_after_reset_keeps_previous_session_handoff() {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let socket_dir = temp.path().join("sock");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let store_root = temp.path().join("store");
    let server = MockHostServer::start(&socket_dir, None, happy_acp_responder);
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let docs = design_docs_for_test(temp.path());
    let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));

    let chat_ctx = ChatLaunchContext::builder()
        .host_socket_path_override(server.socket_path.clone())
        .generation_store_root_override(store_root.clone())
        .preflight_override(Arc::new(StaticPreflight(Ok(sample_preflight()))))
        .service_tuning(
            ServiceTuning::builder()
                .delta_publish_interval(Duration::from_millis(5))
                .build(),
        )
        .setup_timeout(Duration::from_secs(5))
        .service_live_timeout(Duration::from_secs(5))
        .replacement_observer(observer.clone() as Arc<dyn ChatReplacementObserver>)
        .build();

    let started = ensure_for_attach_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
    )
    .await
    .unwrap();
    let previous_token = started.record.spawn_token.clone();
    db.set_coordinator_handoff(
        "- keep the board paused until the operator says otherwise",
        &previous_token,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .unwrap();

    let fail_ctx = ChatLaunchContext::builder()
        .preflight_override(Arc::new(StaticPreflight(Err("adapter missing".to_owned()))))
        .maybe_live_service(started.chat_service.clone())
        .replacement_observer(observer.clone() as Arc<dyn ChatReplacementObserver>)
        .build();
    recreate_after_confirmation_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&fail_ctx)
            .build(),
        &previous_token,
        CoordinatorRecreateReason::OperatorReset,
        false,
    )
    .await
    .expect_err("preflight must fail after the confirmed reset");
    assert_eq!(
        observer.0.lock().unwrap().as_slice(),
        &[ChatReplacementCause::OperatorConfirmed]
    );
    let pending = db.coordinator_tmux_record().unwrap().unwrap();
    assert_eq!(pending.spawn_state, "intended");
    assert_eq!(pending.previous_spawn_token.as_deref(), Some(previous_token.as_str()));
    assert_eq!(pending.pending_start_reason.as_deref(), Some("recreate_operator_reset"));

    let retry = match restart_if_dead_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
        0,
    )
    .await
    .unwrap()
    {
        CoordinatorSupervisorOutcome::Recreated(outcome) => outcome,
        other => panic!("expected recovery after preflight succeeds, got {other:?}"),
    };
    let brief = std::fs::read_to_string(private_initial_prompt_path(&session_dir)).unwrap();
    assert!(
        brief.contains("HANDOFF PRESENT"),
        "brief must credit the previous session, got {brief}"
    );
    assert!(
        !brief.contains("HANDOFF STALE"),
        "fresh handoff from A must not be stale, got {brief}"
    );
    assert!(brief.contains("operator explicitly reset"), "{brief}");
    assert!(brief.contains("keep the board paused"), "{brief}");
    retry.chat_service.unwrap().shutdown().await;
}

#[tokio::test]
async fn login_required_health_replacement_keeps_unauthenticated() {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let socket_dir = temp.path().join("sock");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let store_root = temp.path().join("store");
    let prompt_n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = prompt_n.clone();
    let server = MockHostServer::start(&socket_dir, None, move |request, replies| {
        if request["method"].as_str() == Some("session/prompt")
            && count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
        {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": -32000, "message": "Authentication required: please run claude login"}
            }));
            return;
        }
        happy_acp_responder(request, replies);
    });
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    let fake_tmux = Arc::new(ChatFakeTmux::new(vec![], None, "0"));
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let docs = design_docs_for_test(temp.path());
    let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
    let chat_ctx = ChatLaunchContext::builder()
        .host_socket_path_override(server.socket_path.clone())
        .generation_store_root_override(store_root.clone())
        .preflight_override(Arc::new(StaticPreflight(Ok(sample_preflight()))))
        .service_tuning(
            ServiceTuning::builder()
                .delta_publish_interval(Duration::from_millis(5))
                .build(),
        )
        .setup_timeout(Duration::from_secs(5))
        .service_live_timeout(Duration::from_secs(5))
        .build();
    let started = ensure_for_attach_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build(),
    )
    .await
    .unwrap();
    let service = started.chat_service.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if inspect_chat_health(&service).await == ChatHealth::Healthy {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "chat session did not become healthy before login probe"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    service.queue_engine_prompt("check login".to_owned()).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match inspect_chat_health(&service).await {
            ChatHealth::Unhealthy {
                auth_state: CoordinatorChatAuthState::Unauthenticated,
                ..
            } => break,
            other => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "login-required failure did not stay Unauthenticated, last health {other:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    let mut supervisor_ctx = chat_ctx.clone();
    supervisor_ctx.live_service = Some(service);
    supervisor_ctx.replacement_observer = Some(observer.clone() as Arc<dyn ChatReplacementObserver>);
    let outcome = restart_if_dead_with_chat(
        &CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&supervisor_ctx)
            .build(),
        0,
    )
    .await;
    match outcome {
        Ok(CoordinatorSupervisorOutcome::Recreated(recreated)) => {
            recreated.chat_service.unwrap().shutdown().await;
        }
        Ok(other) => panic!("expected Recreated after login-required failure, got {other:?}"),
        Err(error) => {
            let message = format!("{error:#}");
            assert!(
                message.contains("Claude login required"),
                "recreate may fail login on the still-unauthenticated host, got {message}"
            );
        }
    }
    let causes = observer.0.lock().unwrap().clone();
    assert!(
        causes.iter().any(|cause| matches!(
            cause,
            ChatReplacementCause::Unhealthy {
                auth_state: CoordinatorChatAuthState::Unauthenticated,
                ..
            }
        )),
        "replacement must carry Unauthenticated, got {causes:?}"
    );
}

fn happy_codex_acp_responder(request: &Value, replies: &mut Vec<Value>) {
    let id = request["id"].clone();
    match request["method"].as_str() {
        Some("initialize") => {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": {
                        "name": "@agentclientprotocol/codex-acp",
                        "version": "2.14.1-boss.1",
                    },
                    "agentCapabilities": {
                        "sessionCapabilities": {"close": {}},
                        "promptCapabilities": {"image": true},
                    },
                    "_meta": {
                        "jetbrains": {
                            "air": {
                                "version": 1,
                                "capabilities": ["nativeSubagentSessions", "asyncTasks", "codexHooks"],
                            }
                        }
                    }
                }
            }));
        }
        Some("session/new") => {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "sessionId": "sess-codex-1",
                    "modes": {
                        "currentModeId": "permission-profile:boss-coordinator",
                        "availableModes": [{"id": "permission-profile:boss-coordinator", "name": "Routine access"}],
                    }
                }
            }));
        }
        Some("session/set_config_option") | Some("session/set_mode") | Some("session/close") => {
            replies.push(json!({"jsonrpc": "2.0", "id": id, "result": {}}));
        }
        Some("session/prompt") => {
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"stopReason": "end_turn"}
            }));
        }
        _ => {}
    }
}

struct LiveCodexHost {
    _temp_and_server: (tempfile::TempDir, MockHostServer),
    session_dir: PathBuf,
    db: WorkDb,
    tmux: (Tmux, Arc<ChatFakeTmux>),
    docs: Arc<boss_engine_design_docs::DesignDocsService>,
}

async fn live_codex_host() -> (LiveCodexHost, ChatLaunchContext, ChatService) {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let socket_dir = temp.path().join("sock");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let store_root = temp.path().join("store");
    let generation = super::create_generation(store_root.clone()).unwrap();
    let server = MockHostServer::start(&socket_dir, Some(generation.wire_path()), happy_codex_acp_responder);
    let endpoint = HostEndpoint {
        socket_path: server.socket_path.clone(),
        peer_pid: i32::try_from(std::process::id()).unwrap(),
    };
    super::super::codex_backend::initialize(
        &endpoint,
        temp.path(),
        ("gpt-5.3-codex", None),
        Duration::from_secs(5),
        super::super::codex_policy::CodexLaunchPolicy::RoutineAccess,
    )
    .await
    .unwrap();
    std::fs::write(generation.dir().join("setup-complete"), "").unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
    db.record_coordinator_tmux_spawn_intent_with_driver(
        COORDINATOR_SESSION_NAME,
        "codex-token",
        ("gpt-5.3-codex", None),
        (CoordinatorDriver::Codex, Some("0.177.3")),
        CoordinatorBackend::Chat,
        (Some(generation.id()), None, Some("first_creation")),
    )
    .unwrap();
    db.record_coordinator_tmux_session_created("codex-token").unwrap();
    let fake_tmux = Arc::new(ChatFakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some("codex-token"),
        "0",
    ));
    let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let docs = design_docs_for_test(temp.path());
    let ctx = ChatLaunchContext::builder()
        .host_socket_path_override(server.socket_path.clone())
        .generation_store_root_override(store_root.clone())
        .service_tuning(
            ServiceTuning::builder()
                .delta_publish_interval(Duration::from_millis(5))
                .build(),
        )
        .setup_timeout(Duration::from_secs(5))
        .service_live_timeout(Duration::from_secs(5))
        .build();
    let record = db.coordinator_tmux_record().unwrap().unwrap();
    let service = super::adopt_chat_session(&db, &tmux, &record, &session_dir, Some(&ctx))
        .await
        .unwrap();
    (
        LiveCodexHost {
            _temp_and_server: (temp, server),
            session_dir,
            db,
            tmux: (tmux, fake_tmux),
            docs,
        },
        ctx,
        service,
    )
}

fn spawn_with_chat<'a>(host: &'a LiveCodexHost, chat: &'a ChatLaunchContext) -> CoordinatorSpawn<'a> {
    CoordinatorSpawn::builder()
        .work_db(&host.db)
        .tmux(&host.tmux.0)
        .create_tmux(&host.tmux.0)
        .model("opus")
        .working_directory(&host.session_dir)
        .version_probe(&NoneProbe)
        .design_docs(&host.docs)
        .backend(CoordinatorBackend::Chat)
        .chat(chat)
        .build()
}

fn assert_host_not_closed_or_killed(host: &LiveCodexHost) {
    assert!(
        !host
            .tmux
            .1
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("if-shell")),
        "healthy Codex host must not be killed during health checks"
    );
    assert!(
        !host
            .tmux
            .1
            .calls()
            .iter()
            .any(|call| call.get(2).map(String::as_str) == Some("new-session")),
        "healthy Codex host must not be replaced during health checks"
    );
    assert!(
        !host
            ._temp_and_server
            .1
            .client_lines()
            .iter()
            .any(|line| line["method"] == "session/close"),
        "healthy Codex host must not receive session/close during health checks"
    );
}

#[tokio::test]
async fn supervisor_pass_with_codex_keeps_healthy_host() {
    let (host, ctx, service) = live_codex_host().await;
    let mut supervisor_ctx = ctx.clone();
    supervisor_ctx.live_service = Some(service.clone());
    let outcome = restart_if_dead_with_chat(&spawn_with_chat(&host, &supervisor_ctx), 0)
        .await
        .unwrap();
    assert!(
        matches!(outcome, CoordinatorSupervisorOutcome::Healthy),
        "expected Healthy for the recorded Codex session, got {outcome:?}"
    );
    assert_eq!(inspect_chat_health(&service).await, ChatHealth::Healthy);
    assert_host_not_closed_or_killed(&host);
    service.shutdown().await;
}

#[tokio::test]
async fn restart_adoption_with_codex_keeps_healthy_host() {
    let (host, ctx, service) = live_codex_host().await;
    service.shutdown().await;
    let outcome = restart_if_dead_with_chat(&spawn_with_chat(&host, &ctx), 0)
        .await
        .unwrap();
    let adopted = match outcome {
        CoordinatorSupervisorOutcome::AdoptedChat { chat_service, record } => {
            assert_eq!(record.driver, CoordinatorDriver::Codex);
            chat_service
        }
        other => panic!("expected AdoptedChat for the recorded Codex session, got {other:?}"),
    };
    assert_eq!(inspect_chat_health(&adopted).await, ChatHealth::Healthy);
    assert_host_not_closed_or_killed(&host);
    adopted.shutdown().await;
}

#[tokio::test]
async fn queued_prune_spares_a_later_retry_generation_under_size_pressure() {
    let dir = tempfile::tempdir().unwrap();
    let store_root = dir.path().join("generations");
    let store = GenerationStore::new(&store_root);
    let old = store.create().unwrap();
    std::fs::write(old.wire_path(), vec![b'a'; 128]).unwrap();

    let barrier = Arc::new(tokio::sync::Mutex::new(()));
    let held = barrier.clone().lock_owned().await;

    let initial = store.create().unwrap();
    std::fs::write(initial.wire_path(), vec![b'b'; 128]).unwrap();
    let policy = RetentionPolicy {
        max_age: Duration::from_secs(3600),
        max_total_bytes: 64,
    };
    let initial_prune =
        prune_generations_after_with_policy(barrier.clone(), store_root.clone(), initial.id().to_owned(), policy);

    let retry = store.create().unwrap();
    let retry_payload = vec![b'c'; 256];
    std::fs::write(retry.wire_path(), &retry_payload).unwrap();
    let retry_prune =
        prune_generations_after_with_policy(barrier.clone(), store_root.clone(), retry.id().to_owned(), policy);

    drop(held);
    initial_prune.await.unwrap();
    retry_prune.await.unwrap();

    assert!(!old.dir().exists(), "old generation before initial should be pruned");
    assert!(
        !initial.dir().exists(),
        "initial generation before retry should be pruned by retry's prune"
    );
    assert!(
        retry.dir().exists(),
        "later retry generation must survive all queued prunes"
    );
    assert_eq!(
        std::fs::read(retry.wire_path()).unwrap(),
        retry_payload,
        "retry generation history file must survive intact"
    );
}
