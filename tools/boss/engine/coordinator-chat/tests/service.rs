//! The chat service end to end: the real `boss-agent-host` binary relaying a
//! scripted child, the service attached through the host's socket.
//!
//! The scripted child replays a recorded journal. A `from_agent` step is a
//! line the agent says on its own; a `to_agent` step is a gate: the child
//! waits for exactly that line from the client, so each test says what the
//! service must write and in which order, and the agent only moves on when it
//! does. A line that does not match fails the child (exit code 3), which
//! stops the host and so the test.
//!
//! Paths to the helper binaries come from the environment because Bazel
//! stages them in the test's runfiles (see this package's `BUILD.bazel`).

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_acp_client::schema::{
    CancelNotification, ContentBlock, PromptRequest, RequestId, RequestPermissionOutcome, RequestPermissionResponse,
    SelectedPermissionOutcome, TextContent,
};
use boss_agent_host::Handshake;
use boss_agent_host::journal::{Direction, WireRecord};
use boss_engine_coordinator_chat::{
    ChatBackend, ChatError, ChatPush, ChatService, ConnectionStatus, CredentialRedactor, Generation, GenerationStore,
    HostEndpoint, IntentLog, IntentRecordKind, PromptOrigin, REDACTED_PLACEHOLDER, ServiceConfig, ServiceTuning,
    WithdrawReason, WriteHook, read_intent_file,
};
use boss_protocol::{
    CoordinatorChatConnectionPhase, CoordinatorChatFetchOutcome, CoordinatorChatItemKind, CoordinatorChatMessageItem,
    CoordinatorChatMessageRole, CoordinatorChatOperation, CoordinatorChatOutcome, CoordinatorChatPermissionRequestItem,
    CoordinatorChatPermissionResolution, CoordinatorChatToolStatus, CoordinatorChatTopicUpdate, TopicEventPayload,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

const STEP_TIMEOUT: Duration = Duration::from_secs(20);

/// The generation's write credential. It appears in the agent's output, in a
/// tool's input and result, and in an engine prompt; none of it may leave.
const CREDENTIAL: &str = "wsk-9f8e7d6c5b4a3210";

const SESSION: &str = "sess-1";

#[path = "service/attribution.rs"]
mod attribution;
#[path = "service/cancellation.rs"]
mod cancellation;
#[path = "service/steering.rs"]
mod steering;
#[path = "service/turn_boundary.rs"]
mod turn_boundary;
#[path = "service/withdrawal.rs"]
mod withdrawal;

fn helper(var: &str) -> PathBuf {
    PathBuf::from(std::env::var(var).unwrap_or_else(|_| panic!("{var} is not set; run this under bazel test")))
}

// ---- the script ---------------------------------------------------------------

fn script_record(dir: Direction, line: String) -> String {
    serde_json::to_string(&WireRecord {
        seq: 0,
        ts_ms: 0,
        dir,
        line,
        invalid: None,
    })
    .unwrap()
}

/// A line the agent says.
fn says(line: String) -> String {
    script_record(Direction::FromAgent, line)
}

/// A line the agent waits for from the client.
fn expects(line: String) -> String {
    script_record(Direction::ToAgent, line)
}

fn rpc(value: Value) -> String {
    value.to_string()
}

fn initialize_request() -> String {
    rpc(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}))
}

fn initialize_response() -> String {
    rpc(json!({"jsonrpc": "2.0", "id": 1, "result": {
        "protocolVersion": 1,
        "agentInfo": {"name": "scripted-agent", "version": "1"},
        "_meta": {"jetbrains": {"air": {"version": 1, "capabilities": ["asyncTasks", "backgroundSubagents"]}}},
    }}))
}

fn session_new_request() -> String {
    rpc(json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/session", "mcpServers": []}}))
}

fn session_new_response() -> String {
    rpc(json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SESSION, "modes": {"currentModeId": "auto"}}}))
}

/// The four lines that set a session up. The service does not set sessions
/// up (the coordinator lifecycle does), so [`Harness::establish_session`]
/// plays that part and every script starts with them.
fn session_setup() -> Vec<String> {
    vec![
        expects(initialize_request()),
        says(initialize_response()),
        expects(session_new_request()),
        says(session_new_response()),
    ]
}

fn update(update: Value) -> String {
    rpc(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": SESSION, "update": update}}))
}

fn chunk(text: &str) -> String {
    chunk_of("msg-1", text)
}

fn chunk_of(message_id: &str, text: &str) -> String {
    update(json!({
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text},
        "messageId": message_id,
    }))
}

fn tool_call(id: &str, command: &str) -> String {
    update(json!({
        "sessionUpdate": "tool_call", "toolCallId": id, "title": command, "kind": "execute",
        "status": "pending", "rawInput": {"command": command},
    }))
}

fn tool_result(id: &str, text: &str) -> String {
    update(json!({
        "sessionUpdate": "tool_call_update", "toolCallId": id, "status": "completed",
        "content": [{"type": "content", "content": {"type": "text", "text": text}}],
    }))
}

/// The agent asks for permission. The agent numbers its own requests, from
/// 0 and independently of the client.
fn permission_request(agent_request_id: i64, tool_call_id: &str, title: &str) -> String {
    rpc(json!({
        "jsonrpc": "2.0", "id": agent_request_id, "method": "session/request_permission",
        "params": {
            "sessionId": SESSION,
            "toolCall": {"toolCallId": tool_call_id, "title": title, "kind": "execute", "status": "pending",
                         "rawInput": {"command": title}},
            "options": [
                {"optionId": "allow-once", "name": "Yes", "kind": "allow_once"},
                {"optionId": "reject", "name": "No", "kind": "reject_once"},
            ],
        },
    }))
}

fn prompt_response(id: i64, stop_reason: &str) -> String {
    rpc(json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": stop_reason}}))
}

const IMAGE_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x0b\x40\0\0\x07\x08";

fn image_prompt_request(id: i64, text: &str) -> String {
    use base64::Engine;
    let mut request: Value = serde_json::from_str(&prompt_request(id, text)).unwrap();
    let content = request["params"]["prompt"].as_array_mut().unwrap();
    if text.is_empty() {
        content.clear();
    }
    content.push(json!({"type":"image", "data":base64::engine::general_purpose::STANDARD.encode(IMAGE_BYTES), "mimeType":"image/png"}));
    rpc(request)
}

fn image_attachment(harness: &Harness) -> boss_protocol::CoordinatorChatSendAttachment {
    let source = harness.generation.dir().join(format!("{CREDENTIAL}.dat"));
    std::fs::write(&source, IMAGE_BYTES).unwrap();
    boss_protocol::CoordinatorChatSendAttachment {
        path: source.to_string_lossy().into_owned(),
    }
}

/// The `session/prompt` line the service must write. Built from the typed
/// schema, as the service builds it, so only the wire contract (method,
/// id, session, text) is what this pins.
fn prompt_request(id: i64, text: &str) -> String {
    let params = serde_json::to_value(PromptRequest::new(
        SESSION.to_owned(),
        vec![ContentBlock::Text(TextContent::new(text))],
    ))
    .unwrap();
    rpc(json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params}))
}

fn permission_answer(agent_request_id: i64, outcome: RequestPermissionOutcome) -> String {
    let result = serde_json::to_value(RequestPermissionResponse::new(outcome)).unwrap();
    rpc(json!({"jsonrpc": "2.0", "id": agent_request_id, "result": result}))
}

fn permission_selected(agent_request_id: i64, option_id: &str) -> String {
    permission_answer(
        agent_request_id,
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id.to_owned())),
    )
}

fn permission_cancelled(agent_request_id: i64) -> String {
    permission_answer(agent_request_id, RequestPermissionOutcome::Cancelled)
}

fn cancel_notification() -> String {
    let params = serde_json::to_value(CancelNotification::new(SESSION.to_owned())).unwrap();
    rpc(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params}))
}

// ---- the host -------------------------------------------------------------------

/// A real agent host over a scripted child, with a generation directory the
/// host's journal is written into.
struct Harness {
    dir: tempfile::TempDir,
    generation: Generation,
    host: Child,
    socket: PathBuf,
    conn_diag: Arc<HostConnDiag>,
}

impl Harness {
    async fn start(script: &[String], child_args: &[&str]) -> Self {
        Self::start_child(script, child_args, "BOSS_AGENT_HOST_TEST_CHILD").await
    }

    async fn start_child(script: &[String], child_args: &[&str], child_var: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The service refuses a socket in a directory others can enter, and a
        // temporary directory is not necessarily private.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let (generation, host, socket) =
            Self::start_generation_in(dir.path(), "h.sock", "script.jsonl", script, child_args, child_var).await;
        Self {
            dir,
            generation,
            host,
            socket,
            conn_diag: Arc::new(HostConnDiag::default()),
        }
    }

    async fn start_generation_in(
        dir: &std::path::Path,
        socket_name: &str,
        script_name: &str,
        script: &[String],
        child_args: &[&str],
        child_var: &str,
    ) -> (Generation, Child, PathBuf) {
        let store = GenerationStore::new(dir.join("chat"));
        let generation = store.create().unwrap();
        let script_path = dir.join(script_name);
        std::fs::write(&script_path, script.join("\n") + "\n").unwrap();
        let socket = dir.join(socket_name);
        let host = Command::new(helper("BOSS_AGENT_HOST_TEST_BIN"))
            .arg("--socket")
            .arg(&socket)
            .arg("--journal")
            .arg(generation.wire_path())
            .arg("--")
            .arg(helper(child_var))
            .arg(&script_path)
            .args(child_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(STEP_TIMEOUT, async {
            while UnixStream::connect(&socket).await.is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the host starts listening");
        (generation, host, socket)
    }

    fn host_pid(&self) -> i32 {
        i32::try_from(self.host.id().expect("the host is running")).unwrap()
    }

    fn config(&self) -> ServiceConfig {
        self.config_with(self.host_pid(), tuning())
    }

    fn config_with(&self, peer_pid: i32, tuning: ServiceTuning) -> ServiceConfig {
        ServiceConfig {
            generation: self.generation.clone(),
            endpoint: HostEndpoint {
                socket_path: self.socket.clone(),
                peer_pid,
            },
            redactor: CredentialRedactor::new(CREDENTIAL),
            tuning,
        }
    }

    async fn start_service(&self) -> ChatService {
        ChatService::start(self.config()).await.unwrap()
    }

    /// Plays the coordinator lifecycle: sends `initialize` and `session/new`
    /// over a connection of its own, which it closes once both are answered.
    async fn establish_session(&self) {
        let mut client =
            RawClient::connect_with_diag(&self.socket, 1, self.conn_diag.clone(), "establish_session").await;
        client.send(&initialize_request()).await;
        client.wait_for_response(1).await;
        client.send(&session_new_request()).await;
        client.wait_for_response(2).await;
    }

    fn intent_log(&self) -> Vec<IntentRecordKind> {
        read_intent_file(&self.generation.intent_path())
            .unwrap()
            .into_iter()
            .map(|record| record.kind)
            .collect()
    }
}

fn tuning() -> ServiceTuning {
    ServiceTuning {
        delta_publish_interval: Duration::from_millis(20),
        snapshot_interval_records: 500,
        reconnect_initial_delay: Duration::from_millis(20),
        reconnect_max_delay: Duration::from_millis(100),
        ..ServiceTuning::default()
    }
}

/// Low-overhead record of client handshake/close order and service liveness
/// transitions, printed with a stable marker when a raw client loses its
/// connection to the host. Events are ordered as seen by the test, not by the
/// host, which may observe a different order.
#[derive(Default)]
struct HostConnDiag {
    events: Mutex<Vec<String>>,
    second_live_before_shutdown: Mutex<Option<bool>>,
}

impl HostConnDiag {
    fn record(&self, event: impl std::fmt::Display) {
        let mut events = self.events.lock().unwrap();
        let seq = events.len() + 1;
        events.push(format!("#{seq} {event}"));
    }

    fn track_service(self: &Arc<Self>, label: &str, service: &ChatService) -> ServiceDiag {
        let label = label.to_owned();
        let mut status = service.status();
        let initial = status.borrow_and_update().clone();
        let saw_live = Arc::new(AtomicBool::new(initial == ConnectionStatus::Live));
        self.record(format!(
            "service:{label}:started({})",
            connection_status_label(&initial)
        ));
        let watcher = if matches!(initial, ConnectionStatus::Stopped { .. }) {
            None
        } else {
            let diag = self.clone();
            let label = label.clone();
            let saw_live = saw_live.clone();
            Some(tokio::spawn(async move {
                while status.changed().await.is_ok() {
                    let current = status.borrow_and_update().clone();
                    if current == ConnectionStatus::Live {
                        saw_live.store(true, Ordering::Release);
                    }
                    let stopped = matches!(current, ConnectionStatus::Stopped { .. });
                    diag.record(format!("service:{label}:status({})", connection_status_label(&current)));
                    if stopped {
                        break;
                    }
                }
            }))
        };
        ServiceDiag {
            diag: self.clone(),
            label,
            saw_live,
            watcher,
        }
    }

    fn format_line(&self) -> String {
        let second_live = match *self.second_live_before_shutdown.lock().unwrap() {
            Some(true) => "true",
            Some(false) => "false",
            None => "unknown",
        };
        let events = self.events.lock().unwrap().join(", ");
        format!("COORD_CHAT_HOST_CONN_DIAG second_live_before_shutdown={second_live} events=[{events}]")
    }
}

struct ServiceDiag {
    diag: Arc<HostConnDiag>,
    label: String,
    saw_live: Arc<AtomicBool>,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl ServiceDiag {
    async fn shutdown(mut self, service: &ChatService) {
        let current = service.status().borrow().clone();
        let live_now = current == ConnectionStatus::Live;
        let went_live = live_now || self.saw_live.load(Ordering::Acquire);
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
        if self.label == "second" {
            *self.diag.second_live_before_shutdown.lock().unwrap() = Some(went_live);
        }
        self.diag.record(format!(
            "service:{}:shutdown_requested(live_now={live_now},went_live={went_live},status={})",
            self.label,
            connection_status_label(&current)
        ));
        service.shutdown().await;
        self.diag.record(format!("service:{}:shutdown_returned", self.label));
    }
}

impl Drop for ServiceDiag {
    fn drop(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
    }
}

fn connection_status_label(status: &ConnectionStatus) -> &'static str {
    match status {
        ConnectionStatus::Connecting => "Connecting",
        ConnectionStatus::CatchingUp => "CatchingUp",
        ConnectionStatus::Live => "Live",
        ConnectionStatus::Reconnecting { .. } => "Reconnecting",
        ConnectionStatus::Stopped { .. } => "Stopped",
    }
}

/// A client that speaks the host's wire contract directly, without any of
/// the service: the part of the coordinator lifecycle that sets a session up,
/// and, by connecting, a way to displace the service's own connection.
struct RawClient {
    lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    write: tokio::net::unix::OwnedWriteHalf,
    diag: Option<(Arc<HostConnDiag>, String)>,
}

impl RawClient {
    fn connection_lost(diag: &Option<(Arc<HostConnDiag>, String)>, error: Option<&std::io::Error>) -> ! {
        let detail = error.map(|error| format!(": {error}")).unwrap_or_default();
        let message = match diag {
            Some((diag, label)) => {
                diag.record(format!("raw:{label}:closed{detail}"));
                format!("the host closed the connection{detail}\n{}", diag.format_line())
            }
            None => format!("the host closed the connection{detail}"),
        };
        panic!("{message}");
    }

    async fn connect(socket: &std::path::Path, replay_from: u64) -> Self {
        Self::connect_inner(socket, replay_from, None).await
    }

    async fn connect_with_diag(
        socket: &std::path::Path,
        replay_from: u64,
        diag: Arc<HostConnDiag>,
        label: &str,
    ) -> Self {
        Self::connect_inner(socket, replay_from, Some((diag, label.to_owned()))).await
    }

    async fn connect_inner(
        socket: &std::path::Path,
        replay_from: u64,
        diag: Option<(Arc<HostConnDiag>, String)>,
    ) -> Self {
        let stream = UnixStream::connect(socket).await.unwrap();
        let (read, mut write) = stream.into_split();
        write
            .write_all(format!("{}\n", Handshake::new(replay_from).line()).as_bytes())
            .await
            .unwrap();
        if let Some((diag, label)) = &diag {
            diag.record(format!("raw:{label}:handshake_sent"));
        }
        Self {
            lines: BufReader::new(read).lines(),
            write,
            diag,
        }
    }

    async fn send(&mut self, line: &str) {
        let result = self.write.write_all(format!("{line}\n").as_bytes()).await;
        if let Err(error) = result {
            Self::connection_lost(&self.diag, Some(&error));
        }
    }

    async fn wait_for_response(&mut self, id: i64) {
        tokio::time::timeout(STEP_TIMEOUT, async {
            loop {
                let next = self.lines.next_line().await;
                let line = match next {
                    Ok(Some(line)) => line,
                    Ok(None) => Self::connection_lost(&self.diag, None),
                    Err(error) => Self::connection_lost(&self.diag, Some(&error)),
                };
                let record: WireRecord = serde_json::from_str(&line).unwrap();
                let message: Value = serde_json::from_str(&record.line).unwrap();
                if record.dir == Direction::FromAgent && message["id"] == json!(id) && message.get("result").is_some() {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for the response to request {id}"));
    }
}

impl Drop for RawClient {
    fn drop(&mut self) {
        if let Some((diag, label)) = &self.diag {
            diag.record(format!("raw:{label}:dropped"));
        }
    }
}

// ---- watching the service -----------------------------------------------------

/// Everything the service published, in order.
#[derive(Clone)]
struct Recorder(Arc<Mutex<Vec<ChatPush>>>);

impl Recorder {
    fn attach(service: &ChatService) -> Self {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let mut pushes = service.subscribe();
        let sink = recorded.clone();
        tokio::spawn(async move {
            loop {
                match pushes.recv().await {
                    Ok(push) => sink.lock().unwrap().push(push),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        Self(recorded)
    }

    fn all(&self) -> Vec<ChatPush> {
        self.0.lock().unwrap().clone()
    }

    /// Everything published, as the app would receive it on the wire.
    fn wire_text(&self) -> String {
        self.all()
            .into_iter()
            .map(|push| serde_json::to_string(&TopicEventPayload::from(push)).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

async fn wait_fetch(
    service: &ChatService,
    what: &str,
    ready: impl Fn(&CoordinatorChatFetchOutcome) -> bool,
) -> Box<CoordinatorChatFetchOutcome> {
    tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            let fetched = service.fetch(0).await.unwrap();
            if ready(&fetched) {
                return fetched;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn wait_status(service: &ChatService, what: &str, ready: impl Fn(&ConnectionStatus) -> bool) {
    let mut status = service.status();
    tokio::time::timeout(STEP_TIMEOUT, status.wait_for(|status| ready(status)))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for {what}; the status is {:?}",
                *service.status().borrow()
            )
        })
        .unwrap();
}

async fn wait_live(service: &ChatService) {
    wait_status(service, "the service to be live", |status| {
        *status == ConnectionStatus::Live
    })
    .await;
}

#[tokio::test]
async fn an_attached_watcher_refuses_the_teardown_freeze_until_it_detaches() {
    let mut script = session_setup();
    // Never sent: it keeps the child, and so the host, running.
    script.push(expects(prompt_request(3, "never sent")));
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;

    let watcher = service.watch();
    assert!(service.freeze_if_quiescent().await.unwrap().is_err());
    drop(watcher);
    assert!(service.freeze_if_quiescent().await.unwrap().is_ok());
}

#[tokio::test]
async fn unattended_permissions_are_denied_on_live_and_recovered_turns() {
    for recover in [false, true] {
        let mut script = session_setup();
        script.extend([
            expects(prompt_request(3, "evaluate")),
            says(permission_request(0, "dangerous", "touch forbidden")),
            expects(permission_cancelled(0)),
            says(prompt_response(3, "end_turn")),
            expects(prompt_request(4, "next event")),
            says(prompt_response(4, "end_turn")),
        ]);
        let harness = Harness::start(&script, &[]).await;
        harness.establish_session().await;
        if recover {
            let service = harness.start_service().await;
            wait_live(&service).await;
            service.queue_engine_prompt("evaluate".into()).await.unwrap();
            wait_fetch(&service, "permission before restart", |f| {
                pending_permission(f).is_some()
            })
            .await;
            service.shutdown().await;
        }
        let service = ChatService::start(harness.config_with(
            harness.host_pid(),
            ServiceTuning {
                deny_permissions: true,
                ..tuning()
            },
        ))
        .await
        .unwrap();
        wait_live(&service).await;
        assert!(service.answer_permission("0", "allow-once").await.is_err());
        if !recover {
            service.queue_engine_prompt("evaluate".into()).await.unwrap();
        }
        let mut next = service.queue_engine_prompt_tracked("next event".into()).await.unwrap();
        tokio::time::timeout(STEP_TIMEOUT, next.wait_sent())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(STEP_TIMEOUT, next.into_turn_end().wait())
            .await
            .unwrap();
        // `is_idle()` also requires a live host. After the scripted agent
        // emits its last `end_turn` the child exits, so a faster scheduler
        // can drop the link before this assertion. The property under test
        // is that auto-deny did not leave a turn or permission waiting.
        let snapshot = service.activity_snapshot().await.unwrap();
        assert!(
            !snapshot.has_active_turn && snapshot.queued_prompts == 0,
            "unattended permission denial must leave no in-flight turn: {snapshot:?}"
        );
        assert_ne!(snapshot.phase, CoordinatorChatConnectionPhase::WaitingForPermission);
        // No human callback or timer is involved: the reply is written from
        // the same host-frame handler that receives/replays the request.
        // Journal `seq` is the ordering authority; `ts_ms` is wall-clock and
        // must not be used as a latency bound (clocks step, and a loaded
        // worker can take more than a few dozen milliseconds to append).
        let records = boss_engine_coordinator_chat::read_wire_file_if_exists(&harness.generation.wire_path()).unwrap();
        let request = records
            .iter()
            .find(|r| r.dir == Direction::FromAgent && r.line.contains("session/request_permission"))
            .unwrap();
        let response = records
            .iter()
            .find(|r| r.dir == Direction::ToAgent && r.line == permission_cancelled(0))
            .unwrap();
        if !recover {
            assert_eq!(
                response.seq,
                request.seq + 1,
                "permission denial must be the next journal record after the request"
            );
        }
        service.shutdown().await;
    }
}

fn messages(
    fetched: &CoordinatorChatFetchOutcome,
    role: CoordinatorChatMessageRole,
) -> Vec<&CoordinatorChatMessageItem> {
    fetched
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            CoordinatorChatItemKind::Message(message) if message.role == role => Some(message),
            _ => None,
        })
        .collect()
}

fn texts(fetched: &CoordinatorChatFetchOutcome, role: CoordinatorChatMessageRole) -> Vec<&str> {
    messages(fetched, role)
        .into_iter()
        .map(|message| message.text.as_str())
        .collect()
}

fn pending_permission(fetched: &CoordinatorChatFetchOutcome) -> Option<&CoordinatorChatPermissionRequestItem> {
    fetched.items.iter().find_map(|item| match &item.kind {
        CoordinatorChatItemKind::PermissionRequest(request)
            if request.resolution == CoordinatorChatPermissionResolution::Pending =>
        {
            Some(request)
        }
        _ => None,
    })
}

fn stop_reasons(fetched: &CoordinatorChatFetchOutcome) -> Vec<&str> {
    fetched
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            CoordinatorChatItemKind::TurnBoundary(boundary) => boundary.stop_reason.as_deref(),
            _ => None,
        })
        .collect()
}

fn turns_ended(fetched: &CoordinatorChatFetchOutcome) -> usize {
    stop_reasons(fetched).len()
}

// ---- tests --------------------------------------------------------------------

#[tokio::test]
async fn a_message_streams_a_permission_is_answered_and_the_credential_never_leaves() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "status please")),
        // The credential is split across two chunks.
        says(chunk("Checking. The key is wsk-9f8e7d")),
        says(chunk("6c5b4a3210 so keep it quiet. ")),
        says(tool_call(
            "toolu_1",
            &format!("boss handoff write --authorization {CREDENTIAL} -"),
        )),
        // The agent's request 3 and the client's request 3 (this prompt) are
        // unrelated. The answer must go out under 3 and be taken for the
        // agent's request, not mistaken for anything to do with the prompt.
        says(permission_request(3, "toolu_1", "boss handoff write")),
        expects(permission_selected(3, "allow-once")),
        says(tool_result("toolu_1", &format!("```text\nused {CREDENTIAL}\n```"))),
        says(chunk_of("msg-2", "All done.")),
        says(prompt_response(3, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    let recorder = Recorder::attach(&service);
    wait_live(&service).await;

    // Things the service refuses before it queues anything.
    for (text, id) in [("   ", "cm-empty"), ("hello", "")] {
        let refused = service.send_operator_message(text.to_owned(), id.to_owned()).await;
        assert!(
            matches!(refused, Err(ChatError::Rejected(_))),
            "{text:?}/{id:?}: {refused:?}"
        );
    }

    service
        .send_operator_message("status please".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();
    // A retry of an accepted send is answered, not queued again (the script
    // has one prompt: a second would fail the agent).
    service
        .send_operator_message("status please".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();

    let waiting = wait_fetch(&service, "the permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;
    assert_eq!(
        waiting.state.phase,
        CoordinatorChatConnectionPhase::WaitingForPermission
    );
    let request = pending_permission(&waiting).unwrap();
    assert_eq!(request.request_id, "3");
    assert!(!request.title.contains(CREDENTIAL));

    let unknown_request = service.answer_permission("7", "allow-once").await;
    assert!(
        matches!(unknown_request, Err(ChatError::FailedPrecondition(_))),
        "unknown request: {unknown_request:?}"
    );
    let unknown_option = service.answer_permission("3", "not-an-option").await;
    assert!(
        matches!(unknown_option, Err(ChatError::Rejected(_))),
        "unknown option: {unknown_option:?}"
    );
    service.answer_permission("3", "allow-once").await.unwrap();
    let again = service.answer_permission("3", "allow-once").await;
    assert!(
        matches!(again, Err(ChatError::AlreadyExists(_))),
        "answered twice: {again:?}"
    );

    let done = wait_fetch(&service, "the turn to end", |fetched| turns_ended(fetched) == 1).await;
    assert_eq!(stop_reasons(&done), ["end_turn"]);
    assert_eq!(done.state.phase, CoordinatorChatConnectionPhase::Idle);

    // The operator's message is in the conversation as the operator's.
    let operator = messages(&done, CoordinatorChatMessageRole::Operator);
    assert_eq!(operator.len(), 1);
    assert_eq!(operator[0].text, "status please");
    assert_eq!(operator[0].client_message_id.as_deref(), Some("cm-1"));
    // The coordinator's answer is whole, with the credential gone from the
    // middle of a word that arrived in two pieces.
    let answer = texts(&done, CoordinatorChatMessageRole::Coordinator).join("");
    assert_eq!(
        answer,
        format!("Checking. The key is {REDACTED_PLACEHOLDER} so keep it quiet. All done.")
    );
    // The permission request resolved with the option chosen.
    assert!(done.items.iter().any(|item| matches!(
        &item.kind,
        CoordinatorChatItemKind::PermissionRequest(request)
            if matches!(&request.resolution, CoordinatorChatPermissionResolution::Selected { option_id, .. } if option_id == "allow-once")
    )));
    assert!(done.items.iter().any(|item| matches!(
        &item.kind,
        CoordinatorChatItemKind::ToolCall(call) if call.status == CoordinatorChatToolStatus::Completed
    )));

    // Streamed text went out as deltas that carry their offsets and add up to
    // the message they belong to. Wait for the last delta to be published.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let published = recorder.all();
    let mut by_item: Vec<(String, usize, String)> = Vec::new();
    for push in &published {
        if let CoordinatorChatTopicUpdate::Delta { delta } = &push.update {
            match by_item.iter_mut().find(|(id, _, _)| *id == delta.item_id) {
                Some((_, next, text)) => {
                    assert_eq!(delta.offset, *next, "a delta continues where the one before it ended");
                    *next += delta.text.len();
                    text.push_str(&delta.text);
                }
                None => {
                    assert_eq!(delta.offset, 0);
                    by_item.push((delta.item_id.clone(), delta.text.len(), delta.text.clone()));
                }
            }
        }
    }
    assert!(!by_item.is_empty(), "the answer was streamed");
    for (item_id, _, streamed) in &by_item {
        let item = done
            .items
            .iter()
            .find(|item| item.id == *item_id)
            .expect("a streamed message ends as an item");
        let CoordinatorChatItemKind::Message(message) = &item.kind else {
            panic!("{item_id} is not a message");
        };
        assert!(
            message.text.starts_with(streamed.as_str()),
            "{streamed:?} is a prefix of {:?}",
            message.text
        );
    }
    assert!(published.iter().all(|push| push.generation == service.generation_id()));

    // Nothing the app was sent or can fetch holds the credential, or the half
    // of it that one chunk carried.
    let wire = recorder.wire_text();
    let fetched = serde_json::to_string(&service.fetch(0).await.unwrap()).unwrap();
    for text in [&wire, &fetched] {
        assert!(!text.contains(CREDENTIAL), "the credential leaked: {text}");
        assert!(!text.contains("wsk-9f8e7d"), "part of the credential leaked: {text}");
    }
    assert!(wire.contains(REDACTED_PLACEHOLDER));

    // The send was accepted into the intent log once, and logged as sent.
    let log = harness.intent_log();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(matches!(
        &log[0],
        IntentRecordKind::Queued {
            origin: PromptOrigin::Operator,
            ..
        }
    ));
    assert!(matches!(&log[1], IntentRecordKind::Sent { request_id, .. } if *request_id == RequestId::Number(3)));
    service.shutdown().await;
}

#[tokio::test]
async fn stop_answers_the_permission_cancels_the_turn_and_returns_queued_messages() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "do the long thing")),
        says(chunk("Starting. ")),
        says(tool_call("toolu_1", "touch x")),
        says(permission_request(0, "toolu_1", "touch x")),
        // Stop: pending permission requests are answered as cancelled first.
        expects(permission_cancelled(0)),
        expects(cancel_notification()),
        says(prompt_response(3, "cancelled")),
        // The engine's prompt was queued and still runs. The operator's was
        // returned to the composer and never sent.
        expects(prompt_request(4, "engine nudge")),
        says(chunk_of("msg-2", "Engine ack.")),
        says(prompt_response(4, "end_turn")),
        // The same draft, sent again under the same client message id.
        expects(prompt_request(5, "second draft")),
        says(chunk_of("msg-3", "Draft ack.")),
        says(prompt_response(5, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;

    service
        .send_operator_message("do the long thing".to_owned(), "cm-a".to_owned())
        .await
        .unwrap();
    wait_fetch(&service, "the permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;
    service
        .send_operator_message("second draft".to_owned(), "cm-b".to_owned())
        .await
        .unwrap();
    service.queue_engine_prompt("engine nudge".to_owned()).await.unwrap();

    let stopped = service.cancel().await.unwrap();
    assert!(stopped.cancelled_turn);
    assert_eq!(stopped.returned_to_composer.len(), 1);
    assert_eq!(
        stopped.returned_to_composer[0].client_message_id.as_deref(),
        Some("cm-b")
    );
    assert_eq!(stopped.returned_to_composer[0].text, "second draft");
    let duplicate = service.answer_permission("0", "allow-once").await;
    assert!(
        matches!(duplicate, Err(ChatError::FailedPrecondition(_))),
        "Stop already cancelled the permission: {duplicate:?}"
    );

    let engine_turn = wait_fetch(&service, "the engine's prompt to run", |fetched| {
        turns_ended(fetched) == 2
    })
    .await;
    assert_eq!(stop_reasons(&engine_turn), ["cancelled", "end_turn"]);
    assert_eq!(
        texts(&engine_turn, CoordinatorChatMessageRole::Engine),
        ["engine nudge"]
    );
    assert!(
        !texts(&engine_turn, CoordinatorChatMessageRole::Operator).contains(&"second draft"),
        "the returned draft was not sent"
    );
    assert!(engine_turn.items.iter().any(|item| matches!(
        &item.kind,
        CoordinatorChatItemKind::PermissionRequest(request)
            if request.resolution == CoordinatorChatPermissionResolution::Cancelled { withdrawn: false }
    )));

    // The composer sends the draft again under the id it already had.
    service
        .send_operator_message("second draft".to_owned(), "cm-b".to_owned())
        .await
        .unwrap();
    let all = wait_fetch(&service, "the draft to run", |fetched| turns_ended(fetched) == 3).await;
    assert_eq!(
        texts(&all, CoordinatorChatMessageRole::Operator),
        ["do the long thing", "second draft"]
    );

    // Stop with nothing running does nothing.
    let idle = service.cancel().await.unwrap();
    assert!(!idle.cancelled_turn && idle.returned_to_composer.is_empty());

    // The withdrawal is in the intent log, with its reason.
    assert!(harness.intent_log().iter().any(|kind| matches!(
        kind,
        IntentRecordKind::Withdrawn {
            reason: WithdrawReason::StopReturnedToComposer,
            ..
        }
    )));
    service.shutdown().await;
}

#[tokio::test]
async fn an_engine_prompt_goes_ahead_of_an_operator_message_queued_before_it() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "first")),
        says(permission_request(0, "toolu_1", "touch x")),
        expects(permission_selected(0, "allow-once")),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(4, "engine nudge")),
        says(prompt_response(4, "end_turn")),
        expects(prompt_request(5, "operator later")),
        says(prompt_response(5, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;

    service
        .send_operator_message("first".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();
    wait_fetch(&service, "the permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;
    // Queued in this order during the turn; sent in the other.
    service
        .send_operator_message("operator later".to_owned(), "cm-2".to_owned())
        .await
        .unwrap();
    service.queue_engine_prompt("engine nudge".to_owned()).await.unwrap();
    service.answer_permission("0", "allow-once").await.unwrap();

    let all = wait_fetch(&service, "three turns", |fetched| turns_ended(fetched) == 3).await;
    assert_eq!(texts(&all, CoordinatorChatMessageRole::Engine), ["engine nudge"]);
    assert_eq!(
        texts(&all, CoordinatorChatMessageRole::Operator),
        ["first", "operator later"]
    );
    service.shutdown().await;
}

#[tokio::test]
async fn a_fetch_after_a_dropped_push_returns_what_changed_since() {
    let mut script = session_setup();
    script.push(expects(prompt_request(3, "tell me a story")));
    for word in 1..=20 {
        script.push(says(chunk(&format!("word{word:02} "))));
    }
    script.extend([
        says(tool_call("toolu_1", "boss task list")),
        says(tool_result("toolu_1", "T1 running")),
        says(chunk_of("msg-2", "The end.")),
        says(prompt_response(3, "end_turn")),
    ]);
    // The agent speaks every 15 ms, so a fetch can land mid-answer.
    let harness = Harness::start(&script, &["--delay-ms", "15"]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    let recorder = Recorder::attach(&service);
    wait_live(&service).await;

    service
        .send_operator_message("tell me a story".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();

    // Mid-answer, a fetch shows the message so far, as the safe text.
    let mid = wait_fetch(&service, "a message in progress", |fetched| {
        fetched
            .in_progress
            .as_ref()
            .is_some_and(|progress| progress.text.len() > 20)
    })
    .await;
    let in_progress = mid.in_progress.unwrap();
    assert!(in_progress.text.starts_with("word01 word02 "), "{:?}", in_progress.text);

    // The app saw the tool call start and then lost every push after it.
    let seen = tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            let tool_started = recorder.all().into_iter().find_map(|push| match push.update {
                CoordinatorChatTopicUpdate::Item { item }
                    if matches!(item.kind, CoordinatorChatItemKind::ToolCall(_)) =>
                {
                    Some(item.seq)
                }
                _ => None,
            });
            if let Some(seq) = tool_started {
                return seq;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the tool call was published");
    wait_fetch(&service, "the turn to end", |fetched| turns_ended(fetched) == 1).await;

    let recovered = service.fetch(seen).await.unwrap();
    let tool = recovered
        .items
        .iter()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::ToolCall(call) => Some((item, call)),
            _ => None,
        })
        .expect("a tool call that finished after the app last heard of it is news");
    assert_eq!(tool.1.status, CoordinatorChatToolStatus::Completed);
    assert!(
        tool.0.seq <= seen && tool.0.updated_seq > seen,
        "created before, changed after"
    );
    assert_eq!(stop_reasons(&recovered), ["end_turn"]);
    assert!(
        texts(&recovered, CoordinatorChatMessageRole::Coordinator)
            .join("")
            .contains("The end.")
    );
    assert!(
        messages(&recovered, CoordinatorChatMessageRole::Operator).is_empty(),
        "the operator's message was before the cut"
    );
    assert_eq!(recovered.last_seq, service.fetch(0).await.unwrap().last_seq);
    assert!(recovered.in_progress.is_none());

    // And a fetch that is up to date has nothing to add.
    let nothing = service.fetch(recovered.last_seq).await.unwrap();
    assert!(nothing.items.is_empty());
    service.shutdown().await;
}

async fn restart_with_a_queued_message(delete_snapshot: bool) {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "first")),
        says(chunk("Working. ")),
        says(tool_call("toolu_1", "touch x")),
        says(permission_request(0, "toolu_1", "touch x")),
        expects(permission_selected(0, "allow-once")),
        says(tool_result("toolu_1", "ok")),
        says(chunk_of("msg-2", "Finished the first.")),
        says(prompt_response(3, "end_turn")),
        expects(image_prompt_request(4, "second")),
        says(chunk_of("msg-3", "Second answer.")),
        says(prompt_response(4, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;

    // The first engine: a turn is in flight, waiting on a permission request,
    // and a second message is queued behind it.
    let first = harness.start_service().await;
    wait_live(&first).await;
    first
        .send_operator_message("first".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();
    wait_fetch(&first, "the permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;
    first
        .send_operator_message_with_attachments(
            "second".to_owned(),
            "cm-2".to_owned(),
            vec![image_attachment(&harness)],
        )
        .await
        .unwrap();
    std::fs::remove_file(harness.generation.dir().join(format!("{CREDENTIAL}.dat"))).unwrap();
    first.shutdown().await;
    assert!(
        harness.generation.snapshot_path().exists(),
        "a clean stop leaves a snapshot"
    );
    if delete_snapshot {
        // As after a crash, which leaves none: recovery replays from the start.
        std::fs::remove_file(harness.generation.snapshot_path()).unwrap();
    }
    assert!(
        matches!(
            first.send_operator_message("late".to_owned(), "cm-3".to_owned()).await,
            Err(ChatError::NotRunning(_))
        ),
        "a stopped service accepts nothing"
    );

    // The second engine finds the turn, the permission request and the queued
    // message where the first left them.
    let second = harness.start_service().await;
    let before = second.fetch(0).await.unwrap();
    assert_eq!(
        pending_permission(&before).map(|request| request.request_id.as_str()),
        Some("0")
    );
    assert_eq!(
        texts(&before, CoordinatorChatMessageRole::Operator),
        ["first"],
        "the queued one is not sent yet"
    );
    wait_live(&second).await;
    // Recovered intent ids are duplicates even when a caller supplies a different
    // active filter. They must never run new-acceptance attribution callbacks.
    for active_thread_id in [Some("original".to_owned()), Some("different".to_owned()), None] {
        let result = second
            .handle_with_acceptance(
                CoordinatorChatOperation::Send {
                    text: "first".into(),
                    client_message_id: "cm-1".into(),
                    attachments: Vec::new(),
                    active_thread_id,
                    queue_only: false,
                },
                None,
                Box::new(|| panic!("a recovered duplicate cannot change attribution")),
            )
            .await
            .unwrap();
        assert!(matches!(result, CoordinatorChatOutcome::Sent { .. }));
    }
    second.answer_permission("0", "allow-once").await.unwrap();

    let done = wait_fetch(&second, "both turns", |fetched| turns_ended(fetched) == 2).await;
    assert_eq!(texts(&done, CoordinatorChatMessageRole::Operator), ["first", "second"]);
    let coordinator = texts(&done, CoordinatorChatMessageRole::Coordinator).join("|");
    assert!(
        coordinator.contains("Finished the first.") && coordinator.contains("Second answer."),
        "{coordinator}"
    );
    assert_eq!(
        messages(&done, CoordinatorChatMessageRole::Operator)[1]
            .client_message_id
            .as_deref(),
        Some("cm-2")
    );
    assert_eq!(messages(&done, CoordinatorChatMessageRole::Operator)[1].images.len(), 1);
    assert_eq!(done.state.phase, CoordinatorChatConnectionPhase::Idle);
    second.shutdown().await;
}

#[tokio::test]
async fn a_restart_with_a_snapshot_keeps_the_turn_the_permission_and_the_queued_message() {
    restart_with_a_queued_message(false).await;
}

#[tokio::test]
async fn a_restart_with_no_snapshot_replays_from_the_start_and_keeps_the_queued_message() {
    restart_with_a_queued_message(true).await;
}

#[tokio::test]
async fn a_reconnect_replays_what_was_missed_and_accepts_messages_meanwhile() {
    let mut script = session_setup();
    script.push(expects(prompt_request(3, "go")));
    for word in [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    ] {
        script.push(says(chunk(&format!("{word} "))));
    }
    script.extend([
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(4, "after")),
        says(chunk_of("msg-2", "after ok")),
        says(prompt_response(4, "end_turn")),
    ]);
    // One line every 100 ms: a gap of 200 ms or more misses at least one.
    let harness = Harness::start(&script, &["--delay-ms", "100"]).await;
    harness.establish_session().await;
    let slow_to_return = ServiceTuning {
        reconnect_initial_delay: Duration::from_millis(400),
        reconnect_max_delay: Duration::from_millis(400),
        ..tuning()
    };
    let service = ChatService::start(harness.config_with(harness.host_pid(), slow_to_return))
        .await
        .unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("go".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();
    wait_fetch(&service, "the answer to start", |fetched| fetched.in_progress.is_some()).await;
    let seen_before = service.fetch(0).await.unwrap().last_seq;

    // Another client takes the host's one connection. The host closes the
    // service's, which stays away for the reconnect delay.
    let mut status = service.status();
    let thief = RawClient::connect(&harness.socket, seen_before + 1).await;
    tokio::time::timeout(
        STEP_TIMEOUT,
        status.wait_for(|status| matches!(status, ConnectionStatus::Reconnecting { .. })),
    )
    .await
    .expect("the service notices it was displaced")
    .unwrap();

    // While it is away: a message is accepted (it is in the intent log), but
    // Stop and a permission answer cannot be delivered and change nothing.
    service
        .send_operator_message("after".to_owned(), "cm-2".to_owned())
        .await
        .unwrap();
    assert!(matches!(service.cancel().await, Err(ChatError::Disconnected)));
    assert!(matches!(
        service.answer_permission("0", "allow-once").await,
        Err(ChatError::Disconnected)
    ));
    assert!(harness.intent_log().iter().any(|kind| matches!(
        kind,
        IntentRecordKind::Queued { text, .. } if text == "after"
    )));
    drop(thief);

    wait_live(&service).await;
    let done = wait_fetch(&service, "both turns", |fetched| turns_ended(fetched) == 2).await;
    let coordinator = texts(&done, CoordinatorChatMessageRole::Coordinator);
    assert_eq!(
        coordinator[0], "one two three four five six seven eight nine ten ",
        "every chunk, once and in order, though the service missed some live"
    );
    assert_eq!(coordinator[1], "after ok");
    assert_eq!(texts(&done, CoordinatorChatMessageRole::Operator), ["go", "after"]);
    service.shutdown().await;
}

#[tokio::test]
async fn a_message_is_in_the_intent_log_before_the_send_is_acknowledged() {
    // The agent never gets as far as a session: it waits for a line nobody sends.
    let harness = Harness::start(&[expects("never sent".to_owned())], &[]).await;
    let service = harness.start_service().await;
    wait_live(&service).await;

    service
        .send_operator_message("hello".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();
    let log = harness.intent_log();
    assert!(
        matches!(log.as_slice(), [IntentRecordKind::Queued { text, client_message_id, origin: PromptOrigin::Operator, .. }]
            if text == "hello" && client_message_id.as_deref() == Some("cm-1")),
        "{log:?}"
    );
    // Retrying adds nothing; an engine prompt is logged too.
    service
        .send_operator_message("hello".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();
    assert_eq!(service.queue_engine_prompt("brief".to_owned()).await.unwrap(), 2);
    assert_eq!(harness.intent_log().len(), 2);

    // With no session nothing was sent: the conversation is still empty.
    let fetched = service.fetch(0).await.unwrap();
    assert!(fetched.items.is_empty());
    assert_eq!(fetched.state.session_id, None);
    service.shutdown().await;
}

#[tokio::test]
async fn a_prompt_logged_as_sent_that_never_reached_the_host_is_sent_again() {
    let mut script = session_setup();
    // Request 3 was the abandoned attempt; it is never reused.
    script.extend([
        expects(prompt_request(4, "lost message")),
        says(chunk("Got it.")),
        says(prompt_response(4, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    {
        // What the previous engine left: the message was logged as sent and
        // the engine died before the line reached the host's journal.
        let mut log = IntentLog::open(&harness.generation.intent_path()).unwrap();
        let queued = log
            .append_queued(
                PromptOrigin::Operator,
                "lost message",
                Some("cm-9".to_owned()),
                Vec::new(),
            )
            .unwrap();
        log.append_sent(queued.intent_id(), RequestId::Number(3)).unwrap();
    }
    let service = harness.start_service().await;

    let done = wait_fetch(&service, "the turn to end", |fetched| turns_ended(fetched) == 1).await;
    assert_eq!(texts(&done, CoordinatorChatMessageRole::Operator), ["lost message"]);
    let log = harness.intent_log();
    assert!(
        matches!(
            log.as_slice(),
            [
                IntentRecordKind::Queued { .. },
                IntentRecordKind::Sent { request_id: first, .. },
                IntentRecordKind::Requeued { .. },
                IntentRecordKind::Sent { request_id: second, .. },
            ] if *first == RequestId::Number(3) && *second == RequestId::Number(4)
        ),
        "{log:?}"
    );
    service.shutdown().await;
}

#[tokio::test]
async fn the_rpc_backend_maps_operations_to_outcomes() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "via rpc")),
        says(chunk("ok")),
        says(prompt_response(3, "end_turn")),
        // Keeps the agent, and so the host, alive for the rest of the test.
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    let backend: &dyn ChatBackend = &service;

    let sent = backend
        .handle(CoordinatorChatOperation::Send {
            active_thread_id: None,
            queue_only: false,
            text: "via rpc".to_owned(),
            client_message_id: "cm-rpc".to_owned(),
            attachments: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(
        sent,
        CoordinatorChatOutcome::Sent {
            client_message_id: "cm-rpc".to_owned()
        }
    );
    wait_fetch(&service, "the turn to end", |fetched| turns_ended(fetched) == 1).await;

    // A rejected image returns chip feedback and does not enter the intent log.
    let attached = backend
        .handle(CoordinatorChatOperation::Send {
            active_thread_id: None,
            queue_only: false,
            text: "with a picture".to_owned(),
            client_message_id: "cm-img".to_owned(),
            attachments: vec![boss_protocol::CoordinatorChatSendAttachment {
                path: harness
                    .generation
                    .dir()
                    .join("missing.png")
                    .to_string_lossy()
                    .into_owned(),
            }],
        })
        .await;
    assert!(
        matches!(attached, Ok(CoordinatorChatOutcome::AttachmentsRejected { rejections, .. })
        if rejections.len() == 1 && rejections[0].reason == boss_protocol::CoordinatorChatAttachmentRejectionReason::FileAccess)
    );
    assert_eq!(read_intent_file(&harness.generation.intent_path()).unwrap().len(), 2);

    assert_eq!(
        backend.handle(CoordinatorChatOperation::Cancel).await.unwrap(),
        CoordinatorChatOutcome::cancelled(std::iter::empty())
    );
    let fetched = backend
        .handle(CoordinatorChatOperation::Fetch { after_seq: 0 })
        .await
        .unwrap();
    match fetched {
        CoordinatorChatOutcome::Fetch(outcome) => {
            assert_eq!(outcome.generation, service.generation_id());
            assert_eq!(turns_ended(&outcome), 1);
        }
        other => panic!("expected a fetch outcome, got {other:?}"),
    }
    assert!(matches!(
        backend
            .handle(CoordinatorChatOperation::AnswerPermission {
                request_id: "0".to_owned(),
                option_id: "allow-once".to_owned(),
            })
            .await,
        Err(ChatError::FailedPrecondition(_))
    ));
    service.shutdown().await;
    assert!(matches!(
        backend.handle(CoordinatorChatOperation::Cancel).await,
        Err(ChatError::NotRunning(_))
    ));
}

#[tokio::test]
async fn a_socket_served_by_the_wrong_process_is_refused() {
    let harness = Harness::start(&[expects("never sent".to_owned())], &[]).await;
    // Not the host's pid.
    let wrong = ChatService::start(harness.config_with(harness.host_pid() + 1, tuning()))
        .await
        .unwrap();
    wait_status(&wrong, "the wrong peer to be refused", |status| {
        matches!(status, ConnectionStatus::Stopped { reason } if reason.contains("not the expected agent host process"))
    })
    .await;
    let refused = wrong.send_operator_message("hello".to_owned(), "cm-1".to_owned()).await;
    assert!(
        matches!(refused, Err(ChatError::NotRunning(reason)) if reason.contains("not the expected agent host process"))
    );
    assert!(
        harness.intent_log().is_empty(),
        "nothing was accepted for a host that was refused"
    );
}

#[tokio::test]
async fn stop_through_the_rpc_returns_queued_operator_messages() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "running")),
        says(chunk("Working.")),
        says(permission_request(0, "toolu_1", "touch x")),
        expects(permission_cancelled(0)),
        expects(cancel_notification()),
        says(prompt_response(3, "cancelled")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    service
        .send_operator_message("running".to_owned(), "cm-run".to_owned())
        .await
        .unwrap();
    wait_fetch(&service, "the permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;
    service
        .send_operator_message_with_attachments(
            "queued draft".to_owned(),
            "cm-queued".to_owned(),
            vec![image_attachment(&harness)],
        )
        .await
        .unwrap();
    let backend: &dyn ChatBackend = &service;
    match backend.handle(CoordinatorChatOperation::Cancel).await.unwrap() {
        CoordinatorChatOutcome::Cancelled { returned_to_composer } => {
            assert_eq!(returned_to_composer.len(), 1);
            let image = &returned_to_composer[0].images[0];
            assert!(!image.filename.as_ref().unwrap().contains(CREDENTIAL));
            assert_eq!(
                std::fs::read(harness.generation.dir().join(&image.path)).unwrap(),
                IMAGE_BYTES
            );
            assert_eq!(returned_to_composer[0].text, "queued draft");
            assert_eq!(returned_to_composer[0].client_message_id.as_deref(), Some("cm-queued"));
        }
        other => panic!("expected cancelled with drafts, got {other:?}"),
    }
    service.shutdown().await;
}

#[tokio::test]
async fn a_permission_answer_dropped_before_the_journal_can_be_retried() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "retry permission")),
        says(permission_request(99, "toolu_1", "touch x")),
        expects(permission_selected(99, "allow-once")),
        says(prompt_response(3, "end_turn")),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let drop_once = Arc::new(AtomicBool::new(true));
    let hook = WriteHook::new({
        let drop_once = drop_once.clone();
        move |line| {
            if line.contains("\"id\":99") && drop_once.swap(false, Ordering::SeqCst) {
                return false;
            }
            true
        }
    });
    let service = ChatService::start(harness.config_with(
        harness.host_pid(),
        ServiceTuning {
            write_hook: Some(hook),
            ..tuning()
        },
    ))
    .await
    .unwrap();
    wait_live(&service).await;
    service
        .send_operator_message("retry permission".to_owned(), "cm-1".to_owned())
        .await
        .unwrap();
    wait_fetch(&service, "the permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;
    let first = service.answer_permission("99", "allow-once").await;
    assert!(
        matches!(first, Err(ChatError::Disconnected)),
        "the dropped write must surface as disconnected: {first:?}"
    );
    wait_live(&service).await;
    service.answer_permission("99", "allow-once").await.unwrap();
    wait_fetch(&service, "the turn to end", |fetched| turns_ended(fetched) == 1).await;
    service.shutdown().await;
}

#[tokio::test]
async fn a_malformed_journal_line_stops_the_service() {
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncBufReadExt::read_until(&mut BufReader::new(read), b'\n', &mut buf).await;
        let _ = write.write_all(b"this is not a journal record\n").await;
        std::future::pending::<()>().await
    });
    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: tuning(),
    })
    .await
    .unwrap();
    wait_status(
        &service,
        "a protocol failure to stop the service",
        |status| matches!(status, ConnectionStatus::Stopped { reason } if reason.contains("not a journal record")),
    )
    .await;
    server.abort();
}

#[tokio::test]
async fn a_socket_in_a_directory_others_can_enter_is_refused() {
    let harness = Harness::start(&[expects("never sent".to_owned())], &[]).await;
    std::fs::set_permissions(harness.dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let service = harness.start_service().await;
    wait_status(&service, "the directory to be refused", |status| {
        matches!(status, ConnectionStatus::Stopped { reason } if reason.contains("private") && reason.contains("mode 0755"))
    })
    .await;
}

fn wire_record_line(seq: u64, dir: Direction, line: String) -> String {
    format!(
        "{}\n",
        serde_json::to_string(&WireRecord {
            seq,
            ts_ms: seq,
            dir,
            line,
            invalid: None,
        })
        .unwrap()
    )
}

fn takeover_boundary_frame() -> String {
    format!("{}\n", boss_agent_host::TAKEOVER_BOUNDARY_LINE)
}

fn pending_permission_replay_lines() -> Vec<String> {
    vec![
        wire_record_line(1, Direction::ToAgent, initialize_request()),
        wire_record_line(2, Direction::FromAgent, initialize_response()),
        wire_record_line(3, Direction::ToAgent, session_new_request()),
        wire_record_line(4, Direction::FromAgent, session_new_response()),
        wire_record_line(5, Direction::ToAgent, prompt_request(3, "wait here")),
        wire_record_line(6, Direction::FromAgent, permission_request(0, "toolu_1", "touch x")),
    ]
}

#[tokio::test]
async fn permission_answer_and_stop_are_refused_during_catch_up_and_deduplicated_once_live() {
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (release_takeover_tx, release_takeover_rx) = oneshot::channel::<()>();
    let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap();
        for record in pending_permission_replay_lines() {
            write.write_all(record.as_bytes()).await.unwrap();
        }
        write.flush().await.unwrap();
        // Hold back the takeover record until the test checks catch-up behavior.
        let _ = release_takeover_rx.await;
        write.write_all(takeover_boundary_frame().as_bytes()).await.unwrap();
        write.flush().await.unwrap();
        // Record client writes without echoing them back.
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = received_tx.send(line);
        }
    });

    let service = ChatService::start(ServiceConfig {
        generation: generation.clone(),
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: tuning(),
    })
    .await
    .unwrap();

    // Wait until the permission request has been replayed while still catching up.
    wait_fetch(&service, "the replayed permission request", |fetched| {
        pending_permission(fetched).is_some()
    })
    .await;
    assert_eq!(*service.status().borrow(), ConnectionStatus::CatchingUp);

    // Queue a draft so we also verify Stop makes no intent-log change during catch-up.
    service
        .send_operator_message("queued during catch-up".to_owned(), "cm-queued".to_owned())
        .await
        .unwrap();
    assert!(matches!(
        service.answer_permission("0", "allow-once").await,
        Err(ChatError::Disconnected)
    ));
    assert!(matches!(service.cancel().await, Err(ChatError::Disconnected)));

    let log = read_intent_file(&generation.intent_path()).unwrap();
    assert!(
        log.iter().any(|record| matches!(
            &record.kind,
            IntentRecordKind::Queued {
                client_message_id: Some(id),
                text,
                ..
            } if id == "cm-queued" && text == "queued during catch-up"
        )),
        "the queued draft must remain in the intent log after a refused Stop"
    );
    assert!(
        log.iter()
            .all(|record| !matches!(&record.kind, IntentRecordKind::Withdrawn { .. })),
        "Stop during catch-up must not withdraw queued drafts"
    );

    // Release takeover and wait for Live; echo of the answer stays held back.
    release_takeover_tx.send(()).unwrap();
    wait_live(&service).await;

    service.answer_permission("0", "allow-once").await.unwrap();
    assert!(matches!(
        service.answer_permission("0", "allow-once").await,
        Err(ChatError::AlreadyExists(_))
    ));

    let first = tokio::time::timeout(STEP_TIMEOUT, received_rx.recv())
        .await
        .unwrap()
        .expect("one permission response written");
    assert_eq!(first, permission_selected(0, "allow-once"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), received_rx.recv())
            .await
            .is_err(),
        "no second permission response may be written"
    );

    service.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_permission_answer_written_but_never_journalled_can_be_retried_after_reconnect() {
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (conn2_line_tx, conn2_line_rx) = tokio::sync::oneshot::channel::<String>();

    let server = tokio::spawn(async move {
        // Connection 1: send replay + takeover, accept the client's answer write,
        // then drop the connection without echoing/journalling it.
        let (stream1, _) = listener.accept().await.unwrap();
        let (read1, mut write1) = stream1.into_split();
        let mut lines1 = BufReader::new(read1).lines();
        let _ = lines1.next_line().await.unwrap();
        for record in pending_permission_replay_lines() {
            write1.write_all(record.as_bytes()).await.unwrap();
        }
        write1.write_all(takeover_boundary_frame().as_bytes()).await.unwrap();
        write1.flush().await.unwrap();
        let written = lines1.next_line().await.unwrap().expect("answer reached socket");
        assert_eq!(written, permission_selected(0, "allow-once"));
        drop(lines1);
        drop(write1);

        // Connection 2: send takeover (still no echo of the lost answer), and
        // verify the retried answer arrives.
        let (stream2, _) = listener.accept().await.unwrap();
        let (read2, mut write2) = stream2.into_split();
        let mut lines2 = BufReader::new(read2).lines();
        let _ = lines2.next_line().await.unwrap();
        write2.write_all(takeover_boundary_frame().as_bytes()).await.unwrap();
        write2.flush().await.unwrap();
        if let Ok(Some(retry)) = lines2.next_line().await {
            let _ = conn2_line_tx.send(retry);
        }
        std::future::pending::<()>().await
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: tuning(),
    })
    .await
    .unwrap();

    wait_live(&service).await;
    // Write succeeds locally (so the marker is recorded for epoch 1), then the
    // mock host drops the socket without journalling it.
    service.answer_permission("0", "allow-once").await.unwrap();
    wait_status(&service, "reconnect after dropped socket", |status| {
        matches!(status, ConnectionStatus::Reconnecting { .. })
    })
    .await;
    wait_live(&service).await;

    // Epoch 1's marker was cleared on epoch 2's takeover, so retry succeeds.
    service.answer_permission("0", "allow-once").await.unwrap();
    let retried = tokio::time::timeout(STEP_TIMEOUT, conn2_line_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retried, permission_selected(0, "allow-once"));

    service.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn stop_after_permission_answer_with_echo_held_back_sends_no_contradictory_cancel() {
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap();
        for record in pending_permission_replay_lines() {
            write.write_all(record.as_bytes()).await.unwrap();
        }
        write.write_all(takeover_boundary_frame().as_bytes()).await.unwrap();
        write.flush().await.unwrap();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = received_tx.send(line);
        }
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: tuning(),
    })
    .await
    .unwrap();

    wait_live(&service).await;
    service.answer_permission("0", "allow-once").await.unwrap();
    service.cancel().await.unwrap();

    let first = tokio::time::timeout(STEP_TIMEOUT, received_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(STEP_TIMEOUT, received_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, permission_selected(0, "allow-once"));
    assert_eq!(second, cancel_notification());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), received_rx.recv())
            .await
            .is_err(),
        "Stop must not send a contradictory permission cancel after an answer"
    );

    service.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn two_stops_with_echoes_held_back_send_each_permission_cancellation_once() {
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap();
        for record in pending_permission_replay_lines() {
            write.write_all(record.as_bytes()).await.unwrap();
        }
        write.write_all(takeover_boundary_frame().as_bytes()).await.unwrap();
        write.flush().await.unwrap();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = received_tx.send(line);
        }
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: tuning(),
    })
    .await
    .unwrap();

    wait_live(&service).await;
    service.cancel().await.unwrap();
    service.cancel().await.unwrap();

    let first = tokio::time::timeout(STEP_TIMEOUT, received_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(STEP_TIMEOUT, received_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let third = tokio::time::timeout(STEP_TIMEOUT, received_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, permission_cancelled(0));
    assert_eq!(second, cancel_notification());
    assert_eq!(third, cancel_notification());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), received_rx.recv())
            .await
            .is_err(),
        "second Stop must not re-send the permission cancellation"
    );

    service.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn stops_when_host_does_not_confirm_takeover() {
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (handshake_tx, handshake_rx) = tokio::sync::oneshot::channel::<Handshake>();

    // Simulate an older host that accepts the connection, replays records, and
    // never sends a takeover boundary line.
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let first = lines.next_line().await.unwrap().expect("handshake line");
        let handshake: Handshake = serde_json::from_str(&first).expect("valid handshake");
        let _ = handshake_tx.send(handshake);
        write
            .write_all(wire_record_line(1, Direction::ToAgent, initialize_request()).as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
        // Keep the socket open without sending a takeover boundary.
        let _ = lines.next_line().await;
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: ServiceTuning {
            takeover_timeout: Duration::from_millis(150),
            ..tuning()
        },
    })
    .await
    .unwrap();

    let handshake = tokio::time::timeout(STEP_TIMEOUT, handshake_rx).await.unwrap().unwrap();
    assert!(handshake.takeover, "client must opt into takeover fencing");

    let mut status = service.status();
    let reason = tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            if let ConnectionStatus::Stopped { reason } = status.borrow_and_update().clone() {
                return reason;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("service should stop when host does not confirm takeover");
    assert!(
        reason.contains("takeover"),
        "stop reason should explain missing takeover confirmation, got: {reason}"
    );
    assert!(matches!(
        service
            .send_operator_message("hello".to_owned(), "cm-after-timeout".to_owned())
            .await,
        Err(ChatError::NotRunning(_))
    ));

    server.abort();
}

#[tokio::test]
async fn stays_live_when_replay_trickles_past_takeover_timeout() {
    use tokio::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let takeover_timeout = Duration::from_millis(150);
    let trickle = Duration::from_millis(100);

    // Total replay time is well past takeover_timeout; gaps between records
    // are shorter, so an inactivity deadline must keep the service alive.
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap();
        let replay = [
            wire_record_line(1, Direction::ToAgent, initialize_request()),
            wire_record_line(2, Direction::FromAgent, initialize_response()),
            wire_record_line(3, Direction::ToAgent, session_new_request()),
            wire_record_line(4, Direction::FromAgent, session_new_response()),
        ];
        for record in replay {
            write.write_all(record.as_bytes()).await.unwrap();
            write.flush().await.unwrap();
            tokio::time::sleep(trickle).await;
        }
        write.write_all(takeover_boundary_frame().as_bytes()).await.unwrap();
        write.flush().await.unwrap();
        let _ = lines.next_line().await;
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: ServiceTuning {
            takeover_timeout,
            ..tuning()
        },
    })
    .await
    .unwrap();

    wait_live(&service).await;
    assert_eq!(*service.status().borrow(), ConnectionStatus::Live);

    service.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn shutdown_finishes_in_flight_takeover_before_returning() {
    use tokio::net::UnixListener;
    use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

    struct ActiveClient {
        id: u64,
        kick: oneshot::Sender<()>,
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = GenerationStore::new(dir.path().join("chat"));
    let generation = store.create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (service_accepted_tx, service_accepted_rx) = oneshot::channel::<()>();
    let (release_service_tx, release_service_rx) = oneshot::channel::<()>();
    let (service_done_tx, service_done_rx) = oneshot::channel::<()>();
    let (raw_attached_tx, raw_attached_rx) = oneshot::channel::<()>();
    let (reply_gate_tx, reply_gate_rx) = oneshot::channel::<()>();
    let (drain_started_tx, mut drain_started_rx) = mpsc::unbounded_channel::<()>();
    let active: Arc<AsyncMutex<Option<ActiveClient>>> = Arc::new(AsyncMutex::new(None));
    let diag = Arc::new(HostConnDiag::default());

    let server = tokio::spawn({
        let diag = diag.clone();
        async move {
            // First accepted connection is ChatService.
            let (service_stream, _) = listener.accept().await.unwrap();
            let _ = service_accepted_tx.send(());
            let active_for_service = active.clone();
            let service_task = tokio::spawn({
                let diag = diag.clone();
                async move {
                    let _ = release_service_rx.await;
                    let (read, mut write) = service_stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let handshake = lines.next_line().await.unwrap().expect("service handshake line");
                    diag.record("service:second:handshake_read");
                    let parsed: Handshake = serde_json::from_str(&handshake).unwrap();
                    assert!(parsed.takeover, "service must opt into takeover fencing");
                    if let Some(older) = active_for_service.lock().await.take() {
                        let _ = older.kick.send(());
                    }
                    let (kick_tx, _kick_rx) = oneshot::channel();
                    *active_for_service.lock().await = Some(ActiveClient { id: 1, kick: kick_tx });
                    let _ = write.write_all(takeover_boundary_frame().as_bytes()).await;
                    let _ = write.flush().await;
                    diag.record("service:second:boundary_sent");
                    let _ = service_done_tx.send(());
                    // Hold open until the service closes its socket.
                    while let Ok(Some(_)) = lines.next_line().await {}
                    let mut guard = active_for_service.lock().await;
                    if guard.as_ref().is_some_and(|c| c.id == 1) {
                        *guard = None;
                    }
                }
            });

            // Second accepted connection is RawClient.
            let (raw_stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = raw_stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let _ = lines.next_line().await.unwrap().expect("raw handshake line");
            if let Some(older) = active.lock().await.take() {
                let _ = older.kick.send(());
            }
            let (kick_tx, mut kick_rx) = oneshot::channel();
            *active.lock().await = Some(ActiveClient { id: 2, kick: kick_tx });
            let _ = raw_attached_tx.send(());

            tokio::select! {
                _ = &mut kick_rx => {
                    // Displaced by the delayed service handshake: close immediately.
                    drop(write);
                }
                line = lines.next_line() => {
                    if let Ok(Some(req)) = line {
                        let parsed: Value = serde_json::from_str(&req).unwrap();
                        assert_eq!(parsed["method"], "initialize");
                        tokio::select! {
                            _ = &mut kick_rx => {
                                drop(write);
                            }
                            _ = reply_gate_rx => {
                                let record = wire_record_line(1, Direction::FromAgent, initialize_response());
                                let _ = write.write_all(record.as_bytes()).await;
                                let _ = write.flush().await;
                            }
                        }
                    }
                }
            }
            let _ = service_task.await;
        }
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket.clone(),
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: ServiceTuning {
            takeover_timeout: STEP_TIMEOUT,
            takeover_drain_hook: Some(boss_engine_coordinator_chat::TakeoverDrainHook::new({
                let diag = diag.clone();
                move || {
                    diag.record("service:second:takeover_drain_started");
                    let _ = drain_started_tx.send(());
                }
            })),
            ..tuning()
        },
    })
    .await
    .unwrap();
    let service_diag = diag.track_service("second", &service);

    // Wait until the host accepted the Unix connection: the service has sent
    // its handshake into the kernel buffer, before takeover is acknowledged.
    tokio::time::timeout(STEP_TIMEOUT, service_accepted_rx)
        .await
        .unwrap()
        .unwrap();
    wait_status(&service, "service to enter CatchingUp", |status| {
        *status == ConnectionStatus::CatchingUp
    })
    .await;

    let mut shutdown_task = tokio::spawn({
        let service = service.clone();
        async move { service_diag.shutdown(&service).await }
    });

    // Shutdown must reach the takeover drain while the host is still holding
    // the handshake. Shutdown itself is the other arm: if it returns first,
    // the drain is missing.
    tokio::select! {
        message = drain_started_rx.recv() => {
            assert!(
                message.is_some(),
                "shutdown returned before waiting for the host takeover boundary"
            );
        }
        result = &mut shutdown_task => {
            panic!("shutdown returned before waiting for the host takeover boundary: {result:?}");
        }
    }

    // Expected: releasing the handshake lets the host send TakeoverBoundary,
    // which lets shutdown return.
    let _ = release_service_tx.send(());
    tokio::time::timeout(STEP_TIMEOUT, shutdown_task)
        .await
        .expect("shutdown completes once the host confirms takeover")
        .unwrap();
    service_done_rx.await.unwrap();

    {
        let events = diag.events.lock().unwrap();
        let position = |needle: &str| {
            events
                .iter()
                .position(|event| event.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle} in {events:?}"))
        };
        assert!(
            position("takeover_drain_started") < position("handshake_read"),
            "{events:?}"
        );
        assert!(position("handshake_read") < position("boundary_sent"), "{events:?}");
        assert!(position("boundary_sent") < position("shutdown_returned"), "{events:?}");
    }

    let mut raw = RawClient::connect_with_diag(&socket, 1, diag, "establish_session").await;
    raw_attached_rx.await.unwrap();
    raw.send(&initialize_request()).await;
    let _ = reply_gate_tx.send(());
    raw.wait_for_response(1).await;
    server.abort();
}

#[tokio::test]
async fn shutdown_skips_takeover_drain_after_a_frame_on_the_connection() {
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (frame_sent_tx, frame_sent_rx) = oneshot::channel::<()>();
    let drain_started = Arc::new(AtomicBool::new(false));

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap().expect("service handshake line");
        write
            .write_all(wire_record_line(1, Direction::ToAgent, initialize_request()).as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
        let _ = frame_sent_tx.send(());
        let _ = lines.next_line().await;
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: ServiceTuning {
            takeover_timeout: STEP_TIMEOUT,
            takeover_drain_hook: Some(boss_engine_coordinator_chat::TakeoverDrainHook::new({
                let drain_started = drain_started.clone();
                move || drain_started.store(true, Ordering::Release)
            })),
            ..tuning()
        },
    })
    .await
    .unwrap();
    frame_sent_rx.await.unwrap();
    wait_fetch(&service, "the replay frame to be applied", |fetched| {
        fetched.last_seq >= 1
    })
    .await;

    let mut shutdown_task = tokio::spawn({
        let service = service.clone();
        async move { service.shutdown().await }
    });
    tokio::time::timeout(STEP_TIMEOUT, &mut shutdown_task)
        .await
        .expect("shutdown completes after a frame was already received")
        .unwrap();
    assert!(
        !drain_started.load(Ordering::Acquire),
        "shutdown drained even though the host had already sent a frame"
    );
    server.abort();
}

#[tokio::test]
async fn shutdown_skips_takeover_drain_when_the_runtime_gate_is_off() {
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (accepted_tx, accepted_rx) = oneshot::channel::<()>();
    let drain_started = Arc::new(AtomicBool::new(false));

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = accepted_tx.send(());
        // Hold the connection without reading the handshake or confirming
        // takeover, so the drain would wait if it were enabled.
        let _ = std::future::pending::<()>().await;
        drop(stream);
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: ServiceTuning {
            takeover_timeout: STEP_TIMEOUT,
            shutdown_takeover_drain_gate: boss_engine_coordinator_chat::turns::RuntimeGate::new(|| false),
            takeover_drain_hook: Some(boss_engine_coordinator_chat::TakeoverDrainHook::new({
                let drain_started = drain_started.clone();
                move || drain_started.store(true, Ordering::Release)
            })),
            ..tuning()
        },
    })
    .await
    .unwrap();
    accepted_rx.await.unwrap();
    wait_status(&service, "service to enter CatchingUp", |status| {
        *status == ConnectionStatus::CatchingUp
    })
    .await;

    let mut shutdown_task = tokio::spawn({
        let service = service.clone();
        async move { service.shutdown().await }
    });
    tokio::time::timeout(STEP_TIMEOUT, &mut shutdown_task)
        .await
        .expect("shutdown returns without draining when the gate is off")
        .unwrap();
    assert!(
        !drain_started.load(Ordering::Acquire),
        "the runtime gate was off but shutdown still drained"
    );
    server.abort();
}

#[tokio::test]
async fn shutdown_drain_stops_at_the_first_frame_without_a_boundary() {
    use tokio::net::UnixListener;
    use tokio::sync::{mpsc, oneshot};

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let socket = dir.path().join("h.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (handshake_read_tx, handshake_read_rx) = oneshot::channel::<()>();
    let (send_frame_tx, send_frame_rx) = oneshot::channel::<()>();
    let (drain_started_tx, mut drain_started_rx) = mpsc::unbounded_channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap().expect("service handshake line");
        let _ = handshake_read_tx.send(());
        let _ = send_frame_rx.await;
        write
            .write_all(wire_record_line(1, Direction::ToAgent, initialize_request()).as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
        let _ = lines.next_line().await;
    });

    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: socket,
            peer_pid: i32::try_from(std::process::id()).unwrap(),
        },
        redactor: CredentialRedactor::new(CREDENTIAL),
        tuning: ServiceTuning {
            takeover_timeout: STEP_TIMEOUT,
            takeover_drain_hook: Some(boss_engine_coordinator_chat::TakeoverDrainHook::new(move || {
                let _ = drain_started_tx.send(());
            })),
            ..tuning()
        },
    })
    .await
    .unwrap();
    handshake_read_rx.await.unwrap();
    wait_status(&service, "service to enter CatchingUp", |status| {
        *status == ConnectionStatus::CatchingUp
    })
    .await;

    let mut shutdown_task = tokio::spawn({
        let service = service.clone();
        async move { service.shutdown().await }
    });
    tokio::select! {
        biased;
        message = drain_started_rx.recv() => {
            assert!(message.is_some(), "shutdown returned before the drain started");
        }
        result = &mut shutdown_task => {
            panic!("shutdown returned before the drain started: {result:?}");
        }
    }
    let _ = send_frame_tx.send(());
    tokio::time::timeout(STEP_TIMEOUT, shutdown_task)
        .await
        .expect("the first replay frame ends the takeover drain")
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn host_conn_diag_reports_marker_order_and_second_liveness() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("h.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let _ = lines.next_line().await;
        drop(write);
    });

    let diag = Arc::new(HostConnDiag::default());
    diag.record("service:first:started(Connecting)");
    diag.record("service:first:status(Live)");
    diag.record("service:first:shutdown_requested(live_now=true,went_live=true,status=Live)");
    diag.record("service:first:shutdown_returned");
    diag.record("service:second:started(CatchingUp)");
    *diag.second_live_before_shutdown.lock().unwrap() = Some(false);
    diag.record("service:second:shutdown_requested(live_now=false,went_live=false,status=CatchingUp)");
    diag.record("service:second:shutdown_returned");

    let mut raw = RawClient::connect_with_diag(&socket, 1, diag, "establish_session").await;
    let err = tokio::spawn(async move { raw.wait_for_response(1).await })
        .await
        .expect_err("closed host must panic");
    let message = err
        .into_panic()
        .downcast::<String>()
        .expect("panic payload is formatted string");
    let diag_line = message
        .lines()
        .find(|line| line.starts_with("COORD_CHAT_HOST_CONN_DIAG"))
        .expect("failure output must include a COORD_CHAT_HOST_CONN_DIAG line");
    assert!(diag_line.contains("second_live_before_shutdown=false"), "{diag_line}");
    assert!(diag_line.contains("service:first:started(Connecting)"), "{diag_line}");
    assert!(diag_line.contains("service:second:shutdown_returned"), "{diag_line}");
    assert!(
        diag_line.contains("raw:establish_session:handshake_sent"),
        "{diag_line}"
    );
    assert!(diag_line.contains("raw:establish_session:closed"), "{diag_line}");
    server.abort();
}

#[tokio::test]
async fn image_only_send_reaches_acp_and_replays_after_source_is_removed() {
    let bytes = IMAGE_BYTES;
    let mut script = session_setup();
    script.extend([
        expects(image_prompt_request(3, "")),
        says(prompt_response(3, "end_turn")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    let source = harness.generation.dir().join(format!("{CREDENTIAL}.dat"));
    std::fs::write(&source, bytes).unwrap();
    let operation = CoordinatorChatOperation::Send {
        active_thread_id: None,
        queue_only: false,
        text: String::new(),
        client_message_id: "image-only".into(),
        attachments: vec![boss_protocol::CoordinatorChatSendAttachment {
            path: source.to_string_lossy().into_owned(),
        }],
    };
    assert!(matches!(
        service.handle(operation.clone()).await.unwrap(),
        CoordinatorChatOutcome::Sent { .. }
    ));
    let fetched = wait_fetch(&service, "image turn", |f| turns_ended(f) == 1).await;
    let image = messages(&fetched, CoordinatorChatMessageRole::Operator)[0].images[0].clone();
    assert_eq!(image.mime_type, "image/png");
    assert_eq!(image.pixel_width, Some(2880));
    assert_eq!(image.pixel_height, Some(1800));
    assert!(!image.filename.as_ref().unwrap().contains(CREDENTIAL));
    assert_eq!(
        std::fs::read(harness.generation.dir().join(&image.path)).unwrap(),
        bytes
    );
    std::fs::remove_file(source).unwrap();
    // Retrying an accepted id never reads the vanished source or duplicates intent.
    assert!(matches!(
        service.handle(operation).await.unwrap(),
        CoordinatorChatOutcome::Sent { .. }
    ));
    assert_eq!(read_intent_file(&harness.generation.intent_path()).unwrap().len(), 2);
    service.shutdown().await;
    std::fs::remove_file(harness.generation.snapshot_path()).unwrap();
    let recovered = harness.start_service().await;
    let replayed = recovered.fetch(0).await.unwrap();
    assert_eq!(
        messages(&replayed, CoordinatorChatMessageRole::Operator)[0].images,
        vec![image]
    );
    recovered.shutdown().await;
}

#[tokio::test]
async fn missing_stored_image_withdraws_only_its_prompt_and_survives_restart() {
    let mut script = session_setup();
    script.extend([
        expects(prompt_request(3, "first")),
        says(permission_request(0, "toolu_1", "touch x")),
        expects(permission_selected(0, "allow-once")),
        says(prompt_response(3, "end_turn")),
        expects(prompt_request(4, "later")),
        says(prompt_response(4, "end_turn")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    service
        .send_operator_message("first".into(), "first".into())
        .await
        .unwrap();
    wait_fetch(&service, "permission", |f| pending_permission(f).is_some()).await;
    service
        .send_operator_message_with_attachments("broken".into(), "broken".into(), vec![image_attachment(&harness)])
        .await
        .unwrap();
    std::fs::remove_file(harness.generation.images_dir().join("2-0.image")).unwrap();
    service
        .send_operator_message("later".into(), "later".into())
        .await
        .unwrap();
    service
        .handle(CoordinatorChatOperation::AnswerPermission {
            request_id: "0".into(),
            option_id: "allow-once".into(),
        })
        .await
        .unwrap();
    let done = wait_fetch(&service, "later turn", |f| turns_ended(f) == 2).await;
    let incremental = service.fetch(done.last_seq).await.unwrap();
    assert!(incremental.items.iter().any(
        |i| matches!(&i.kind, CoordinatorChatItemKind::Notice(n) if n.text.contains("stored image is unavailable"))
    ));
    assert!(done.items.iter().any(
        |i| matches!(&i.kind, CoordinatorChatItemKind::Notice(n) if n.text.contains("stored image is unavailable"))
    ));
    wait_live(&service).await;
    assert!(
        read_intent_file(&harness.generation.intent_path())
            .unwrap()
            .iter()
            .any(|r| matches!(
                r.kind,
                boss_engine_coordinator_chat::IntentRecordKind::Withdrawn {
                    reason: boss_engine_coordinator_chat::WithdrawReason::ImageUnavailable,
                    ..
                }
            ))
    );
    service.shutdown().await;
    std::fs::remove_file(harness.generation.snapshot_path()).unwrap();
    let restarted = harness.start_service().await;
    wait_live(&restarted).await;
    let replay = restarted.fetch(0).await.unwrap();
    assert!(replay.items.iter().any(
        |i| matches!(&i.kind, CoordinatorChatItemKind::Notice(n) if n.text.contains("stored image is unavailable"))
    ));
    restarted.shutdown().await;
}

#[tokio::test]
async fn send_rejects_fifo_and_oversized_attachment_paths() {
    let mut script = session_setup();
    script.push(expects("never sent".to_owned()));
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;

    let fifo = harness.generation.dir().join("pipe");
    let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
    let fifo_outcome = service
        .send_operator_message_with_image_sources(
            "fifo".into(),
            "cm-fifo".into(),
            vec![boss_engine_coordinator_chat::ImageSource::Path(
                fifo.to_string_lossy().into_owned(),
            )],
        )
        .await;
    assert!(
        matches!(fifo_outcome, Err(ChatError::AttachmentsRejected(ref rejections))
            if rejections.len() == 1
                && rejections[0].reason
                    == boss_protocol::CoordinatorChatAttachmentRejectionReason::NotRegularFile),
        "{fifo_outcome:?}"
    );

    let huge = harness.generation.dir().join("huge.png");
    let file = std::fs::File::create(&huge).unwrap();
    file.set_len(3_750_001).unwrap();
    let huge_outcome = service
        .send_operator_message_with_image_sources(
            "huge".into(),
            "cm-huge".into(),
            vec![boss_engine_coordinator_chat::ImageSource::Path(
                huge.to_string_lossy().into_owned(),
            )],
        )
        .await;
    assert!(
        matches!(huge_outcome, Err(ChatError::AttachmentsRejected(ref rejections))
        if rejections.len() == 1
            && matches!(
                rejections[0].reason,
                boss_protocol::CoordinatorChatAttachmentRejectionReason::TooLarge { .. }
            )),
        "{huge_outcome:?}"
    );
    assert!(read_intent_file(&harness.generation.intent_path()).unwrap().is_empty());
    service.shutdown().await;
}

#[tokio::test]
async fn oversized_batches_leave_no_intent_or_files_and_multi_image_delivery_works() {
    let mut request: Value = serde_json::from_str(&image_prompt_request(3, "two")).unwrap();
    let image = request["params"]["prompt"][1].clone();
    request["params"]["prompt"].as_array_mut().unwrap().push(image);
    let mut script = session_setup();
    script.extend([
        expects(rpc(request)),
        says(prompt_response(3, "end_turn")),
        expects("never sent".to_owned()),
    ]);
    let harness = Harness::start(&script, &[]).await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;
    let attachment = image_attachment(&harness);
    let source = std::path::Path::new(&attachment.path);
    std::fs::OpenOptions::new()
        .write(true)
        .open(source)
        .unwrap()
        .set_len(3_750_000)
        .unwrap();
    for count in [5, 8, 9, 20] {
        let outcome = service
            .handle(CoordinatorChatOperation::Send {
                active_thread_id: None,
                queue_only: false,
                text: "large".into(),
                client_message_id: format!("large-{count}"),
                attachments: vec![attachment.clone(); count],
            })
            .await
            .unwrap();
        assert!(matches!(outcome, CoordinatorChatOutcome::AttachmentsRejected { .. }));
        assert!(read_intent_file(&harness.generation.intent_path()).unwrap().is_empty());
        assert!(!harness.generation.images_dir().exists());
        wait_live(&service).await;
    }
    std::fs::write(source, IMAGE_BYTES).unwrap();
    service
        .send_operator_message_with_attachments("two".into(), "two".into(), vec![attachment.clone(), attachment])
        .await
        .unwrap();
    let done = wait_fetch(&service, "two image turn", |f| turns_ended(f) == 1).await;
    assert_eq!(messages(&done, CoordinatorChatMessageRole::Operator)[0].images.len(), 2);
    wait_live(&service).await;
    service.shutdown().await;
}

#[test]
fn idle_reap_waits_for_a_recent_subagent_only_when_asked_to() {
    use boss_engine_coordinator_chat::{ChatActivitySnapshot, IDLE_REAP_SUBAGENT_WAIT_MS};

    let launched = 10_000_000_u64;
    let snapshot = ChatActivitySnapshot::builder()
        .is_live(true)
        .phase(CoordinatorChatConnectionPhase::Idle)
        .has_session(true)
        .has_active_turn(false)
        .queued_prompts(0_usize)
        .running_subagents(1_usize)
        .latest_running_subagent_started_ms(launched)
        .build();
    let just_inside = launched + IDLE_REAP_SUBAGENT_WAIT_MS - 1;

    assert!(!snapshot.is_quiescent_for_idle_reap(true, just_inside));
    assert!(
        snapshot.is_quiescent_for_idle_reap(true, just_inside + 1),
        "a wedged subagent is capped"
    );
    assert!(snapshot.is_quiescent_for_idle_reap(false, just_inside));
    let mid_turn = ChatActivitySnapshot {
        has_active_turn: true,
        ..snapshot
    };
    assert!(!mid_turn.is_quiescent_for_idle_reap(false, just_inside));
}
