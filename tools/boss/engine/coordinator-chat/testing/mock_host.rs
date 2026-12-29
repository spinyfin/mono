//! In-process mock of `boss-agent-host` shared by the chat-backend tests of the
//! engine core and app crates.
//!
//! The mock listens on a Unix socket, journals wire records, echoes each
//! `ToAgent` line back the way the real host does, answers the session-setup
//! methods, and lets a test hold individual `session/prompt` responses open
//! until it releases them. A test can also stop the mock reading from its
//! socket ([`MockHost::pause_reads`]) to model a stalled host.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_engine_coordinator_chat::{Direction, WireRecord};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Notify, mpsc, oneshot};

type Journal = Arc<Mutex<Vec<WireRecord>>>;

/// A controllable mock agent host. Dropping it stops the listener.
pub struct MockHost {
    pub socket_path: PathBuf,
    shared: Arc<Shared>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockHost {
    /// Binds `dir/host.sock` and starts serving. `initial_records` seed the
    /// journal that a connecting client replays; `wire_path` is where every
    /// journalled record is also appended. With `auto_reply` every prompt is
    /// answered at once; otherwise the test finishes it with
    /// [`Self::finish_prompt`].
    pub fn start(dir: &Path, wire_path: PathBuf, initial_records: Vec<WireRecord>, auto_reply: bool) -> Self {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = dir.join("host.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let shared = Arc::new(
            Shared::builder()
                .log(WireLog {
                    journal: Arc::new(Mutex::new(initial_records)),
                    wire_path,
                })
                .prompts(Prompts {
                    auto_reply: AtomicBool::new(auto_reply),
                    ..Prompts::default()
                })
                .build(),
        );
        let serving = shared.clone();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                serving.connections.fetch_add(1, Ordering::SeqCst);
                serve(stream, &serving).await;
            }
        });
        Self {
            socket_path,
            shared,
            handle,
        }
    }

    /// Total client connections accepted, including reconnects.
    pub fn connection_count(&self) -> usize {
        self.shared.connections.load(Ordering::SeqCst)
    }

    /// Waits until at least `expected` prompts have reached the host.
    pub async fn wait_for_prompt_count(&self, expected: usize) -> Vec<(i64, String)> {
        self.wait_for_prompt_count_within(expected, Duration::from_secs(5))
            .await
    }

    /// Waits until at least `expected` prompts have reached the host, or panics
    /// when `timeout` elapses.
    pub async fn wait_for_prompt_count_within(&self, expected: usize, timeout: Duration) -> Vec<(i64, String)> {
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.shared.prompts.arrived.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let snapshot = self.shared.prompts.sent.lock().unwrap().clone();
                if snapshot.len() >= expected {
                    return snapshot;
                }
                notified.await;
            }
        })
        .await
        .expect("expected prompt did not reach the mock agent host")
    }

    /// Completes a held prompt with an `end_turn` stop reason.
    pub fn finish_prompt(&self, req_id: i64) {
        self.finish_prompt_with(
            req_id,
            json!({ "jsonrpc": "2.0", "id": req_id, "result": { "stopReason": "end_turn" } }),
        );
    }

    /// Completes a held prompt with an arbitrary response.
    pub fn finish_prompt_with(&self, req_id: i64, response: Value) {
        let tx = self
            .shared
            .prompts
            .pending_replies
            .lock()
            .unwrap()
            .remove(&req_id)
            .unwrap_or_else(|| panic!("no pending reply slot for request id {req_id}"));
        tx.send(response).unwrap();
    }

    /// Every `(request id, text)` prompt received so far.
    pub fn sent_prompts(&self) -> Vec<(i64, String)> {
        self.shared.prompts.sent.lock().unwrap().clone()
    }

    /// Switches whether later prompts are answered immediately.
    pub fn set_auto_reply(&self, enabled: bool) {
        self.shared.prompts.auto_reply.store(enabled, Ordering::SeqCst);
    }

    /// Stops reading from connected sockets until [`Self::resume_reads`]: the
    /// client's writes back up once the kernel buffers fill.
    pub fn pause_reads(&self) {
        self.shared.reads.paused.store(true, Ordering::SeqCst);
    }

    /// Resumes reading after [`Self::pause_reads`].
    pub fn resume_reads(&self) {
        self.shared.reads.paused.store(false, Ordering::SeqCst);
        self.shared.reads.resumed.notify_waiters();
    }

    /// Journals `session/prompt` lines but withholds their wire echo (the
    /// record that tells the engine the prompt reached the agent) until
    /// [`Self::release_prompt_echoes`]. The prompt is still counted and, with
    /// auto-reply, answered.
    pub fn hold_prompt_echoes(&self) {
        self.shared.echo.hold.store(true, Ordering::SeqCst);
    }

    /// Stops withholding echoes and delivers the ones held so far.
    pub fn release_prompt_echoes(&self) {
        self.shared.echo.hold.store(false, Ordering::SeqCst);
        let held = std::mem::take(&mut *self.shared.echo.held.lock().unwrap());
        if let Some(out) = self.shared.echo.out.lock().unwrap().as_ref() {
            for frame in held {
                let _ = out.send(frame);
            }
        }
    }

    /// Journals a record as if the agent or host had emitted it. Echoes are
    /// only pushed to live connections made by the host's own handlers; a
    /// client sees this record on its next replay.
    pub fn append_wire(&self, dir: Direction, line: String) -> WireRecord {
        append_wire(&self.shared.log.journal, &self.shared.log.wire_path, dir, line)
    }

    /// Journals a record and pushes it to the current live client.
    pub fn emit_wire(&self, dir: Direction, payload: Value) -> WireRecord {
        self.emit_wire_at(dir, payload, None)
    }

    /// Like [`Self::emit_wire`], with an explicit `ts_ms` when the default
    /// mock epoch would fall outside a wall-clock window (for example the
    /// independent roster's 30-minute recent list).
    pub fn emit_wire_at(&self, dir: Direction, payload: Value, ts_ms: Option<u64>) -> WireRecord {
        let rec = append_wire_with_ts(
            &self.shared.log.journal,
            &self.shared.log.wire_path,
            dir,
            payload.to_string(),
            ts_ms,
        );
        if let Some(out) = self.shared.echo.out.lock().unwrap().as_ref() {
            let _ = out.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
        }
        rec
    }

    /// Appends a `FromAgent` record and pushes it to the current live client,
    /// mirroring a live adapter notification (such as `usage_update`).
    pub fn emit_from_agent(&self, payload: Value) -> WireRecord {
        self.emit_wire(Direction::FromAgent, payload)
    }

    /// Re-announce `initialize` with `nativeSubagentLaunchMode` so later
    /// `subagent_spawned` frames keep the advertised launch mode.
    pub fn announce_native_subagent_launch_mode(&self) {
        self.emit_wire(
            Direction::ToAgent,
            json!({"jsonrpc":"2.0","id":90_001,"method":"initialize","params":{"protocolVersion":1}}),
        );
        self.emit_from_agent(json!({
            "jsonrpc": "2.0",
            "id": 90_001,
            "result": {
                "protocolVersion": 1,
                "agentInfo": { "name": "claude-agent-acp", "version": "0.110.0" },
                "_meta": { "jetbrains": { "air": {
                    "version": 1,
                    "capabilities": ["nativeSubagentLaunchMode"]
                }}}
            }
        }));
    }

    /// Simulate an adapter failing session creation after tmux has started.
    pub fn set_reject_session_new(&self, reject: bool) {
        self.shared.reject_session_new.store(reject, Ordering::SeqCst);
    }

    /// Configures whether `session/set_config_option` with `configId: "effort"`
    /// returns JSON-RPC `-32602` (invalid params / unknown option).
    pub fn set_reject_effort(&self, reject: bool) {
        self.shared.reject_effort.store(reject, Ordering::SeqCst);
    }
}

impl Drop for MockHost {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct WireLog {
    journal: Journal,
    wire_path: PathBuf,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Shared {
    #[builder(default)]
    connections: AtomicUsize,
    log: WireLog,
    prompts: Prompts,
    #[builder(default)]
    reads: ReadGate,
    #[builder(default)]
    echo: EchoGate,
    #[builder(default)]
    reject_effort: AtomicBool,
    #[builder(default)]
    reject_session_new: AtomicBool,
}

/// Prompts the host has received and how it answers them.
#[derive(Default)]
struct Prompts {
    sent: Mutex<Vec<(i64, String)>>,
    arrived: Notify,
    pending_replies: Mutex<HashMap<i64, oneshot::Sender<Value>>>,
    auto_reply: AtomicBool,
}

/// Lets a test stop the host reading from its socket.
#[derive(Default)]
struct ReadGate {
    paused: AtomicBool,
    resumed: Notify,
}

/// Withholds the echo of prompt lines on the live connection.
#[derive(Default)]
struct EchoGate {
    hold: AtomicBool,
    held: Mutex<Vec<String>>,
    out: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
}

async fn serve(stream: tokio::net::UnixStream, shared: &Shared) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut handshake_line = String::new();
    if reader.read_line(&mut handshake_line).await.unwrap_or(0) == 0 {
        return;
    }
    let handshake: Value = serde_json::from_str(handshake_line.trim()).unwrap();
    let replay_from = handshake["replay_from"].as_u64().unwrap_or(1);
    let takeover = handshake["takeover"].as_bool().unwrap_or(false);

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        let mut write_half = write_half;
        while let Some(frame) = out_rx.recv().await {
            if write_half.write_all(frame.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    *shared.echo.out.lock().unwrap() = Some(out_tx.clone());
    let existing: Vec<WireRecord> = shared
        .log
        .journal
        .lock()
        .unwrap()
        .iter()
        .filter(|rec| rec.seq >= replay_from)
        .cloned()
        .collect();
    for rec in existing {
        let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
    }
    if takeover {
        let _ = out_tx.send("{\"takeover_boundary\":true}\n".to_owned());
    }

    // Lines are assembled from `fill_buf` chunks, not `read_line`, so a pause
    // takes effect between chunks and a large line cannot be swallowed whole.
    let mut pending: Vec<u8> = Vec::new();
    loop {
        while shared.reads.paused.load(Ordering::SeqCst) {
            let resumed = shared.reads.resumed.notified();
            tokio::pin!(resumed);
            resumed.as_mut().enable();
            if !shared.reads.paused.load(Ordering::SeqCst) {
                break;
            }
            resumed.await;
        }
        let available = match reader.fill_buf().await {
            Ok(bytes) if !bytes.is_empty() => bytes,
            _ => break,
        };
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        pending.extend_from_slice(&available[..take]);
        reader.consume(take);
        if pending.last() != Some(&b'\n') {
            continue;
        }
        let trimmed = String::from_utf8_lossy(&pending).trim().to_owned();
        pending.clear();
        if trimmed.is_empty() {
            continue;
        }
        let rec = append_wire(
            &shared.log.journal,
            &shared.log.wire_path,
            Direction::ToAgent,
            trimmed.clone(),
        );
        let frame = format!("{}\n", serde_json::to_string(&rec).unwrap());
        let parsed = serde_json::from_str::<Value>(&trimmed);
        let is_prompt = parsed
            .as_ref()
            .is_ok_and(|value| value["method"].as_str() == Some("session/prompt"));
        if is_prompt && shared.echo.hold.load(Ordering::SeqCst) {
            shared.echo.held.lock().unwrap().push(frame);
        } else {
            let _ = out_tx.send(frame);
        }
        let Ok(parsed) = parsed else {
            continue;
        };
        let req_id = parsed["id"].as_i64().unwrap_or(0);
        let reply = |response: Value| {
            let rec = append_wire(
                &shared.log.journal,
                &shared.log.wire_path,
                Direction::FromAgent,
                response.to_string(),
            );
            let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
        };
        match parsed["method"].as_str() {
            Some("initialize") => reply(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": { "name": "claude-agent-acp", "version": "0.110.0" },
                    "_meta": { "jetbrains": { "air": {
                        "version": 1,
                        "capabilities": ["backgroundSubagents", "asyncTasks", "nativeSubagentSessions"]
                    } } }
                }
            })),
            Some("session/new") if shared.reject_session_new.load(Ordering::SeqCst) => {
                reply(json!({
                    "jsonrpc": "2.0", "id": req_id,
                    "error": { "code": -32603, "message": "session state was not found; response is empty" }
                }));
            }
            Some("session/new") => reply(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "sessionId": format!("sess-new-{req_id}"),
                    "modes": { "availableModes": [{ "id": "auto" }] }
                }
            })),
            Some("session/set_config_option")
                if parsed["params"]["configId"].as_str() == Some("effort")
                    && shared.reject_effort.load(Ordering::SeqCst) =>
            {
                reply(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32602, "message": "Unknown config option: effort" }
                }));
            }
            Some("session/set_config_option" | "session/set_mode") => {
                reply(json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
            }
            Some("session/prompt") => {
                let text = parsed["params"]["prompt"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                shared.prompts.sent.lock().unwrap().push((req_id, text));
                shared.prompts.arrived.notify_waiters();
                if shared.prompts.auto_reply.load(Ordering::SeqCst) {
                    reply(json!({ "jsonrpc": "2.0", "id": req_id, "result": { "stopReason": "end_turn" } }));
                } else {
                    let (tx, rx) = oneshot::channel::<Value>();
                    shared.prompts.pending_replies.lock().unwrap().insert(req_id, tx);
                    // A held adapter turn survives engine connection takeover.
                    // Deliver its response to the current connection, as the
                    // real host does, rather than the disconnected requester.
                    let current_out = shared.echo.out.clone();
                    let journal = shared.log.journal.clone();
                    let wire_path = shared.log.wire_path.clone();
                    tokio::spawn(async move {
                        if let Ok(response) = rx.await {
                            let rec = append_wire(&journal, &wire_path, Direction::FromAgent, response.to_string());
                            if let Some(out) = current_out.lock().unwrap().as_ref() {
                                let _ = out.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
                            }
                        }
                    });
                }
            }
            _ => {}
        }
    }
    writer_task.abort();
}

/// Appends a record to the journal and the on-disk wire file.
pub fn append_wire(journal: &Journal, wire_path: &Path, dir: Direction, line: String) -> WireRecord {
    append_wire_with_ts(journal, wire_path, dir, line, None)
}

fn append_wire_with_ts(
    journal: &Journal,
    wire_path: &Path,
    dir: Direction,
    line: String,
    ts_ms: Option<u64>,
) -> WireRecord {
    use std::io::Write;
    let mut locked = journal.lock().unwrap();
    let seq = locked.last().map_or(1, |r| r.seq + 1);
    let rec = WireRecord {
        seq,
        ts_ms: ts_ms.unwrap_or(1_700_000_000_000 + seq),
        dir,
        line,
        invalid: None,
    };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(wire_path) {
        let _ = writeln!(file, "{}", serde_json::to_string(&rec).unwrap());
    }
    locked.push(rec.clone());
    rec
}

/// The wire records of an `initialize` + `session/new` exchange that leaves a
/// session established under `session_id`.
pub fn session_established_records(session_id: &str) -> Vec<WireRecord> {
    let entries = [
        (
            Direction::ToAgent,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        ),
        (
            Direction::FromAgent,
            json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"claude-agent-acp","version":"0.110.0"}}}),
        ),
        (
            Direction::ToAgent,
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp"}}),
        ),
        (
            Direction::FromAgent,
            json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":session_id}}),
        ),
    ];
    entries
        .into_iter()
        .enumerate()
        .map(|(idx, (dir, value))| WireRecord {
            seq: (idx + 1) as u64,
            ts_ms: 1_700_000_000_000 + idx as u64,
            dir,
            line: value.to_string(),
            invalid: None,
        })
        .collect()
}
