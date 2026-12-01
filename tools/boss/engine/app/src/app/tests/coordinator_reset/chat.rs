//! End-to-end reset, authorization, mid-turn queueing, and timeout-withdrawal
//! tests exercising the real `ChatDelivery` + `ChatService` over an in-process
//! mock `boss-agent-host` socket.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, CredentialRedactor, Direction, Generation, GenerationStore, HostEndpoint,
    IntentRecordKind, ServiceConfig, ServiceTuning, WireRecord, WithdrawReason, read_intent_file_if_exists,
};
use boss_engine_runtime::coordinator_tmux::chat_backend::{ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult};
use boss_engine_runtime::coordinator_tmux::chat_delivery::{
    AUTHORIZATION_MARKER_PREFIX, RESET_REQUEST_MARKER_PREFIX, extract_reset_request_id,
};
use boss_engine_runtime::coordinator_tmux::reset_handoff::{DELIVERY_FAILED_PREFIX, is_request_pending_for};
use boss_protocol::{CoordinatorBackend, CoordinatorChatOperation, CoordinatorRecreateReason};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Notify, mpsc, oneshot};

use super::*;

struct MockChatHost {
    socket_path: PathBuf,
    sent_prompts: Arc<StdMutex<Vec<(i64, String)>>>,
    prompt_arrived: Arc<Notify>,
    pending_replies: Arc<StdMutex<HashMap<i64, oneshot::Sender<Value>>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockChatHost {
    fn start(dir: &Path, wire_path: PathBuf, initial_records: Vec<WireRecord>, auto_reply: bool) -> Self {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket_path = dir.join("host.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let sent_prompts = Arc::new(StdMutex::new(Vec::new()));
        let prompt_arrived = Arc::new(Notify::new());
        let pending_replies: Arc<StdMutex<HashMap<i64, oneshot::Sender<Value>>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let journal = Arc::new(StdMutex::new(initial_records));

        let sent_clone = sent_prompts.clone();
        let arrived_clone = prompt_arrived.clone();
        let replies_clone = pending_replies.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut handshake_line = String::new();
                if reader.read_line(&mut handshake_line).await.unwrap_or(0) == 0 {
                    continue;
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

                let existing: Vec<WireRecord> = journal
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

                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim().to_owned();
                    line.clear();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let rec = append_wire(&journal, &wire_path, Direction::ToAgent, trimmed.clone());
                    let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));

                    let Ok(parsed) = serde_json::from_str::<Value>(&trimmed) else {
                        continue;
                    };
                    let req_id = parsed["id"].as_i64().unwrap_or(0);
                    match parsed["method"].as_str() {
                        Some("initialize") => {
                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "protocolVersion": 1,
                                    "agentInfo": { "name": "claude-agent-acp", "version": "0.110.0" },
                                    "_meta": {
                                        "jetbrains": {
                                            "air": {
                                                "version": 1,
                                                "capabilities": ["backgroundSubagents", "asyncTasks"]
                                            }
                                        }
                                    }
                                }
                            });
                            let rec = append_wire(&journal, &wire_path, Direction::FromAgent, response.to_string());
                            let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
                        }
                        Some("session/new") => {
                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "sessionId": format!("sess-new-{req_id}"),
                                    "modes": { "availableModes": [{ "id": "auto" }] }
                                }
                            });
                            let rec = append_wire(&journal, &wire_path, Direction::FromAgent, response.to_string());
                            let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
                        }
                        Some("session/set_config_option" | "session/set_mode") => {
                            let response = json!({ "jsonrpc": "2.0", "id": req_id, "result": {} });
                            let rec = append_wire(&journal, &wire_path, Direction::FromAgent, response.to_string());
                            let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
                        }
                        Some("session/prompt") => {
                            let text = parsed["params"]["prompt"][0]["text"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            sent_clone.lock().unwrap().push((req_id, text));
                            arrived_clone.notify_waiters();

                            if auto_reply {
                                let response = json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": { "stopReason": "end_turn" }
                                });
                                let rec = append_wire(&journal, &wire_path, Direction::FromAgent, response.to_string());
                                let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
                            } else {
                                let (tx, rx) = oneshot::channel::<Value>();
                                replies_clone.lock().unwrap().insert(req_id, tx);
                                let out_tx = out_tx.clone();
                                let journal = journal.clone();
                                let wire_path = wire_path.clone();
                                tokio::spawn(async move {
                                    if let Ok(response) = rx.await {
                                        let rec = append_wire(
                                            &journal,
                                            &wire_path,
                                            Direction::FromAgent,
                                            response.to_string(),
                                        );
                                        let _ = out_tx.send(format!("{}\n", serde_json::to_string(&rec).unwrap()));
                                    }
                                });
                            }
                        }
                        _ => {}
                    }
                }
                writer_task.abort();
            }
        });

        Self {
            socket_path,
            sent_prompts,
            prompt_arrived,
            pending_replies,
            handle,
        }
    }

    async fn wait_for_prompt_count(&self, expected: usize) -> Vec<(i64, String)> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.prompt_arrived.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let snapshot = self.sent_prompts.lock().unwrap().clone();
                if snapshot.len() >= expected {
                    return snapshot;
                }
                notified.await;
            }
        })
        .await
        .expect("expected prompt did not reach mock chat host")
    }

    fn finish_prompt(&self, req_id: i64) {
        let tx = self
            .pending_replies
            .lock()
            .unwrap()
            .remove(&req_id)
            .unwrap_or_else(|| panic!("no pending reply for req_id {req_id}"));
        tx.send(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": { "stopReason": "end_turn" }
        }))
        .unwrap();
    }

    fn sent_prompts(&self) -> Vec<(i64, String)> {
        self.sent_prompts.lock().unwrap().clone()
    }
}

impl Drop for MockChatHost {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn append_wire(journal: &Arc<StdMutex<Vec<WireRecord>>>, wire_path: &Path, dir: Direction, line: String) -> WireRecord {
    use std::io::Write;
    let mut locked = journal.lock().unwrap();
    let seq = locked.last().map_or(1, |r| r.seq + 1);
    let rec = WireRecord {
        seq,
        ts_ms: 1_700_000_000_000 + seq,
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

fn initial_session_wire() -> Vec<WireRecord> {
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
            json!({"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess-chat-1"}}),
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

struct OkPreflight;

#[async_trait::async_trait]
impl ChatPreflightProbe for OkPreflight {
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

/// Isolated in-process chat-backend reset fixture: a live `ServerState`, mock
/// agent host, and coordinator tmux runner.
///
/// Constructed via `chat_fixture` rather than the generated builder —
/// `#[derive(bon::Builder)]` is present solely to satisfy the project's
/// giant-struct convention.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ChatFixture {
    state: Arc<ServerState>,
    sink: Arc<SessionSink>,
    runner: Arc<LiveCoordinatorRunner>,
    session_dir: PathBuf,
    generation: Generation,
    host: MockChatHost,
    _replacement_host: MockChatHost,
    _dir: tempfile::TempDir,
}

async fn chat_fixture(handoff_timeout: Duration, delivery_timeout: Duration, auto_reply: bool) -> ChatFixture {
    let temp = tempfile::tempdir().unwrap();
    let session_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("CLAUDE.md"), "coordinator instructions").unwrap();
    let store_root = temp.path().join("chat-store");
    let generation = GenerationStore::new(store_root.clone()).create().unwrap();
    std::fs::write(generation.dir().join("setup-complete"), b"").unwrap();
    let initial = initial_session_wire();
    {
        use std::io::Write;
        let mut f = std::fs::File::create(generation.wire_path()).unwrap();
        for rec in &initial {
            writeln!(f, "{}", serde_json::to_string(rec).unwrap()).unwrap();
        }
    }
    let sock_dir = temp.path().join("sock-1");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let host = MockChatHost::start(&sock_dir, generation.wire_path(), initial, auto_reply);

    let repl_sock_dir = temp.path().join("sock-2");
    std::fs::create_dir_all(&repl_sock_dir).unwrap();
    let replacement_host = MockChatHost::start(&repl_sock_dir, temp.path().join("repl-wire.jsonl"), Vec::new(), true);

    let runner = Arc::new(LiveCoordinatorRunner::default());
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_app_pid_and_merge_probe(
        cfg,
        None,
        None,
        ServerStateOverrides::builder()
            .coordinator_handoff_timeout(handoff_timeout)
            .coordinator_chat_delivery_timeout(delivery_timeout)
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
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            TOKEN,
            "opus",
            None,
            CoordinatorBackend::Chat,
            (Some(generation.id()), None, None),
        )
        .unwrap();
    state.work_db.record_coordinator_tmux_session_created(TOKEN).unwrap();
    *state.tmux_preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: "/nonexistent/tmux".into(),
        version: boss_tmux::MINIMUM_VERSION,
    };

    let service = ChatService::start(ServiceConfig {
        generation: generation.clone(),
        endpoint: HostEndpoint {
            socket_path: host.socket_path.clone(),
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
    .expect("chat service must reach Live");
    state.set_live_coordinator_chat_service(Some(service));
    state.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .host_socket_path_override(replacement_host.socket_path.clone())
            .generation_store_root_override(store_root)
            .preflight_override(Arc::new(OkPreflight))
            .build(),
    ));

    let sink = make_session_sink();
    state.register_app_session("session-app".into(), sink.clone()).await;

    ChatFixture {
        state,
        sink,
        runner,
        session_dir,
        generation,
        host,
        _replacement_host: replacement_host,
        _dir: temp,
    }
}

#[tokio::test]
async fn chat_handoff_write_replaces_coordinator_with_fresh_brief() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;

    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-chat-1"), reset_request()).await;
    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompts:?}");
    let reset_id = extract_reset_request_id(&prompts[0].1).unwrap().to_owned();
    assert!(
        verify_pending(&f.state, &reset_id).await,
        "pending reset id must verify on the chat backend"
    );
    assert!(!verify_pending(&f.state, "forged").await);
    assert!(
        f.runner.inbox_prompts("[Boss reset request").is_empty(),
        "chat backend must never touch the terminal inbox"
    );

    let write_sink = make_session_sink();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&f.state, &write_sink, "write-chat-1");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    let auth = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    assert!(prompts[0].1.contains(&format!("--authorization {auth} -")));
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- fresh facts from chat coordinator".to_owned(),
            authorization: auth,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));

    let mut completion_seen = false;
    let (request_id, attach) = loop {
        let (reply_id, event) = next_event(&f.sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-chat-1");
                completion_seen = true;
            }
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(attach),
            } => break (request_id, attach),
            other => panic!("expected AttachCoordinatorPane or CoordinatorRecreated, got {other:?}"),
        }
    };
    assert_ne!(attach.spawn_token, TOKEN);
    assert_eq!(attach.backend, CoordinatorBackend::Chat);
    assert!(
        !is_request_pending_for(&reset_id, TOKEN),
        "reset id must be withdrawn once reset finishes"
    );

    let brief = std::fs::read_to_string(
        f.session_dir
            .join(".claude")
            .join(boss_engine_runtime::coordinator_handoff::START_BRIEF_FILENAME),
    )
    .unwrap();
    assert!(brief.contains("HANDOFF PRESENT:"), "{brief}");
    assert!(brief.contains("- fresh facts from chat coordinator"), "{brief}");

    // The replacement chat session must also receive the fresh brief as its first engine prompt.
    let repl_prompts = f._replacement_host.wait_for_prompt_count(1).await;
    assert!(
        repl_prompts[0].1.contains("- fresh facts from chat coordinator"),
        "{repl_prompts:?}"
    );

    f.state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::AttachCoordinatorPane {
                result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
            },
        )
        .await;
    if !completion_seen {
        let (reply_id, event) = next_event(&f.sink).await;
        assert!(matches!(event, FrontendEvent::CoordinatorRecreated), "got {event:?}");
        assert_eq!(reply_id, "reset-chat-1");
    }
    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_reset_made_mid_turn_waits_for_active_turn_then_succeeds() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;

    // Start an operator turn and hold it open.
    let chat_sink = make_session_sink();
    crate::app::coordinator_chat::handle_coordinator_chat(
        dispatch(&f.state, &chat_sink, "send-op"),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                text: "in-flight operator turn".to_owned(),
                client_message_id: "op-mid-1".to_owned(),
                attachments: vec![],
            },
        },
    )
    .await;
    let first = f.host.wait_for_prompt_count(1).await;
    assert_eq!(first[0].1, "in-flight operator turn");

    // Request reset while mid-turn.
    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-mid"), reset_request()).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        f.host.sent_prompts().len(),
        1,
        "reset must wait behind the in-flight turn rather than pre-empting it"
    );

    // Complete the operator turn -> reset request dispatches next.
    f.host.finish_prompt(first[0].0);
    let prompts = f.host.wait_for_prompt_count(2).await;
    assert!(prompts[1].1.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompts:?}");

    // Coordinator writes fresh handoff -> replacement proceeds.
    let write_sink = make_session_sink();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&f.state, &write_sink, "write-mid");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- saved after mid-turn reset".to_owned(),
            authorization: f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap(),
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));

    let mut completion_seen = false;
    let (request_id, attach) = loop {
        let (reply_id, event) = next_event(&f.sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-mid");
                completion_seen = true;
            }
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(attach),
            } => break (request_id, attach),
            other => panic!("unexpected event {other:?}"),
        }
    };
    assert_ne!(attach.spawn_token, TOKEN);
    f.state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::AttachCoordinatorPane {
                result: Ok(boss_protocol::AttachCoordinatorPaneResult {}),
            },
        )
        .await;
    if !completion_seen {
        assert!(matches!(
            next_event(&f.sink).await.1,
            FrontendEvent::CoordinatorRecreated
        ));
    }
    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_timed_out_reset_mid_turn_is_withdrawn_and_never_delivered_late() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_millis(120), false).await;

    let chat_sink = make_session_sink();
    crate::app::coordinator_chat::handle_coordinator_chat(
        dispatch(&f.state, &chat_sink, "send-long"),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                text: "long operator turn".to_owned(),
                client_message_id: "op-long-1".to_owned(),
                attachments: vec![],
            },
        },
    )
    .await;
    let first = f.host.wait_for_prompt_count(1).await;

    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-timeout"), reset_request()).await;
    let (reply_id, event) = next_event(&f.sink).await;
    assert_eq!(reply_id, "reset-timeout");
    let FrontendEvent::Error { message } = event else {
        panic!("expected Error on chat delivery timeout, got {event:?}");
    };
    assert!(
        message.starts_with(&format!(
            "recreate_coordinator: {DELIVERY_FAILED_PREFIX}: chat delivery failed:"
        )),
        "{message}"
    );
    assert!(message.contains("the coordinator is mid-turn"), "{message}");
    assert!(
        message.ends_with("The coordinator session is still running."),
        "{message}"
    );
    assert!(f.runner.position("if-shell").is_none());
    assert!(f.runner.position("new-session").is_none());

    wait_until("failed chat reset must clear reset_in_flight", || {
        !f.state
            .coordinator_reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    })
    .await;

    let intents = read_intent_file_if_exists(&f.generation.intent_path()).unwrap();
    assert!(
        intents.iter().any(|rec| matches!(
            rec.kind,
            IntentRecordKind::Withdrawn {
                reason: WithdrawReason::Timeout,
                ..
            }
        )),
        "timed-out reset must record Withdrawn(Timeout): {intents:?}"
    );

    // End the active turn and send a new operator turn: the timed-out reset must
    // NEVER be delivered late.
    f.host.finish_prompt(first[0].0);
    crate::app::coordinator_chat::handle_coordinator_chat(
        dispatch(&f.state, &chat_sink, "send-after"),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                text: "after timeout".to_owned(),
                client_message_id: "op-after-1".to_owned(),
                attachments: vec![],
            },
        },
    )
    .await;
    let sent = f.host.wait_for_prompt_count(2).await;
    assert_eq!(sent[1].1, "after timeout");
    assert!(
        !sent.iter().any(|(_, text)| text.contains(RESET_REQUEST_MARKER_PREFIX)),
        "timed-out reset must never arrive late: {sent:?}"
    );

    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_turn_ending_without_handoff_write_replaces_before_grace_deadline() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;

    let started = std::time::Instant::now();
    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-no-write"), reset_request()).await;
    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(RESET_REQUEST_MARKER_PREFIX));

    // Adapter completes the reset turn without writing any handoff.
    f.host.finish_prompt(prompts[0].0);

    let mut saw_warning = false;
    let mut saw_attach = false;
    let mut saw_recreated = false;
    while !(saw_warning && saw_attach && saw_recreated) {
        let (reply_id, event) = next_event(&f.sink).await;
        match event {
            FrontendEvent::Error { message } => {
                assert_eq!(reply_id, "reset-no-write");
                assert!(message.contains("no fresh handoff was written"), "{message}");
                saw_warning = true;
            }
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-no-write");
                saw_recreated = true;
            }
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
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "turn_ended must end grace immediately instead of waiting 30s: {:?}",
        started.elapsed()
    );
    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_handoff_show_redeliver_and_adoption_deliver_authorization_through_chat_queue() {
    let f = chat_fixture(Duration::from_secs(5), Duration::from_secs(5), false).await;
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let auth = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();

    // Start an active turn so --redeliver happens mid-turn (the real case: the
    // coordinator runs `boss handoff show --redeliver` inside a tool call!).
    let chat_sink = make_session_sink();
    crate::app::coordinator_chat::handle_coordinator_chat(
        dispatch(&f.state, &chat_sink, "send-active"),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                text: "turn calling show --redeliver".to_owned(),
                client_message_id: "op-auth-1".to_owned(),
                attachments: vec![],
            },
        },
    )
    .await;
    let first = f.host.wait_for_prompt_count(1).await;

    let mut ctx = dispatch(&f.state, &f.sink, "show-redeliver-1");
    ctx.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_get_coordinator_handoff(
        ctx,
        FrontendRequest::GetCoordinatorHandoff { redeliver: true },
    )
    .await;
    let (_, response) = next_event(&f.sink).await;
    let FrontendEvent::CoordinatorHandoffResult {
        authorization_delivery: Some(delivery),
        ..
    } = &response
    else {
        panic!("expected delivery report, got {response:?}");
    };
    assert!(delivery.requested, "{delivery:?}");
    assert!(
        delivery.detail.contains("queued for the main coordinator chat session"),
        "{delivery:?}"
    );
    assert!(!format!("{response:?}").contains(&auth));

    // A repeat redeliver while waiting coalesces instead of queueing twice.
    let mut ctx2 = dispatch(&f.state, &f.sink, "show-redeliver-2");
    ctx2.peer_pid = Some(std::process::id() as libc::pid_t);
    coordinator_handoff::handle_get_coordinator_handoff(
        ctx2,
        FrontendRequest::GetCoordinatorHandoff { redeliver: true },
    )
    .await;
    let (_, response2) = next_event(&f.sink).await;
    let FrontendEvent::CoordinatorHandoffResult {
        authorization_delivery: Some(delivery2),
        ..
    } = &response2
    else {
        panic!("expected coalesced delivery report, got {response2:?}");
    };
    assert!(
        delivery2.requested
            && delivery2.detail.contains("main coordinator chat session")
            && delivery2.detail.contains("already pending"),
        "{delivery2:?}"
    );

    // Finish the active turn -> queued authorization prompt is sent and confirmed.
    f.host.finish_prompt(first[0].0);
    let prompts = f.host.wait_for_prompt_count(2).await;
    assert!(prompts[1].1.starts_with(AUTHORIZATION_MARKER_PREFIX), "{prompts:?}");
    assert!(prompts[1].1.contains(&auth));
    let auth_id = authorization_id_from_prompt(&prompts[1].1).to_owned();
    assert!(authorization::verify(&f.state, &auth_id, true).await);
    assert!(!authorization::verify(&f.state, &auth_id, false).await);

    wait_until("confirmed chat auth delivery must be recorded in work_db", || {
        f.state
            .work_db
            .coordinator_handoff_authorization_delivered_to(TOKEN)
            .unwrap()
    })
    .await;

    // Completing the authorization prompt's turn clears the pending id.
    f.host.finish_prompt(prompts[1].0);
    wait_until("authorization pending state must clear at turn end", || {
        f.state
            .coordinator_authorization_delivery_pending
            .lock()
            .unwrap()
            .is_none()
    })
    .await;
    assert!(!authorization::verify(&f.state, &auth_id, true).await);

    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn adopted_chat_coordinator_without_delivery_marker_receives_authorization_once() {
    let f = chat_fixture(Duration::from_secs(5), Duration::from_secs(5), true).await;
    f.state.work_db.clear_coordinator_handoff_authorization().unwrap();
    assert!(
        !f.state
            .work_db
            .coordinator_handoff_authorization_delivered_to(TOKEN)
            .unwrap()
    );

    let attach = tokio::spawn(sessions::attach_coordinator_to_registered_app(f.state.clone()));
    assert_eq!(acknowledge_attach(&f.state, &f.sink).await, TOKEN);
    attach.await.unwrap();

    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(AUTHORIZATION_MARKER_PREFIX), "{prompts:?}");
    let auth = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    assert!(prompts[0].1.contains(&auth));
    wait_until("adopted chat coordinator delivery marker must be recorded", || {
        f.state
            .work_db
            .coordinator_handoff_authorization_delivered_to(TOKEN)
            .unwrap()
    })
    .await;

    // A second attach must not queue authorization again.
    let attach2 = tokio::spawn(sessions::attach_coordinator_to_registered_app(f.state.clone()));
    assert_eq!(acknowledge_attach(&f.state, &f.sink).await, TOKEN);
    attach2.await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(f.host.sent_prompts().len(), 1);

    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_reset_delivery_failure_when_service_missing_names_chat_delivery_step() {
    let f = chat_fixture(Duration::from_secs(5), Duration::from_secs(5), true).await;
    f.state.clear_coordinator_chat_service().await;

    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-no-svc"), reset_request()).await;
    let (reply_id, event) = next_event(&f.sink).await;
    assert_eq!(reply_id, "reset-no-svc");
    let FrontendEvent::Error { message } = event else {
        panic!("expected Error, got {event:?}");
    };
    assert_eq!(
        message,
        "recreate_coordinator: coordinator did not receive the handoff request: chat delivery failed: \
         coordinator chat service is not running. The coordinator session is still running."
    );
    assert!(f.runner.position("if-shell").is_none());
    assert!(f.runner.position("new-session").is_none());
}

#[tokio::test]
async fn chat_grace_timeout_replaces_coordinator_with_stale_brief_and_warning() {
    let f = chat_fixture(Duration::from_millis(120), Duration::from_secs(5), false).await;
    f.state
        .work_db
        .set_coordinator_handoff("- older saved fact", TOKEN, 1_700_000_000)
        .unwrap();

    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-grace-timeout"), reset_request()).await;
    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompts:?}");
    let reset_id = extract_reset_request_id(&prompts[0].1).unwrap().to_owned();

    // Do not write a handoff and do not end the reset turn: grace must expire
    // with the missing-handoff warning and replace with a STALE brief.
    let mut saw_warning = false;
    let mut saw_attach = false;
    let mut saw_recreated = false;
    while !(saw_warning && saw_attach && saw_recreated) {
        let (reply_id, event) = next_event(&f.sink).await;
        match event {
            FrontendEvent::Error { message } => {
                assert_eq!(reply_id, "reset-grace-timeout");
                assert!(message.contains("no fresh handoff was written"), "{message}");
                saw_warning = true;
            }
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-grace-timeout");
                saw_recreated = true;
            }
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(attach),
            } => {
                assert_ne!(attach.spawn_token, TOKEN);
                assert_eq!(attach.backend, CoordinatorBackend::Chat);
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
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(
        !is_request_pending_for(&reset_id, TOKEN),
        "reset id must be withdrawn after grace timeout"
    );
    let brief = std::fs::read_to_string(
        f.session_dir
            .join(".claude")
            .join(boss_engine_runtime::coordinator_handoff::START_BRIEF_FILENAME),
    )
    .unwrap();
    assert!(brief.contains("HANDOFF STALE:"), "{brief}");
    assert!(brief.contains("- older saved fact"), "{brief}");

    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_forced_reset_skips_chat_delivery_and_replaces_with_stale_brief() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;
    f.state
        .work_db
        .set_coordinator_handoff("- prior fact before forced reset", TOKEN, 1_700_000_000)
        .unwrap();

    let forced = FrontendRequest::RecreateCoordinator {
        expected_spawn_token: TOKEN.to_owned(),
        reason: CoordinatorRecreateReason::OperatorReset,
        force_without_handoff: true,
    };
    sessions::handle_recreate_coordinator(dispatch(&f.state, &f.sink, "reset-forced"), forced).await;

    let mut saw_attach = false;
    let mut saw_recreated = false;
    while !(saw_attach && saw_recreated) {
        let (reply_id, event) = next_event(&f.sink).await;
        match event {
            FrontendEvent::CoordinatorRecreated => {
                assert_eq!(reply_id, "reset-forced");
                saw_recreated = true;
            }
            FrontendEvent::EngineRequest {
                request_id,
                request: EngineToAppRequest::AttachCoordinatorPane(attach),
            } => {
                assert_ne!(attach.spawn_token, TOKEN);
                assert_eq!(attach.backend, CoordinatorBackend::Chat);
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
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(
        f.host.sent_prompts().is_empty(),
        "forced reset must skip chat handoff delivery: {:?}",
        f.host.sent_prompts()
    );
    let brief = std::fs::read_to_string(
        f.session_dir
            .join(".claude")
            .join(boss_engine_runtime::coordinator_handoff::START_BRIEF_FILENAME),
    )
    .unwrap();
    assert!(brief.contains("HANDOFF STALE:"), "{brief}");

    f.state.clear_coordinator_chat_service().await;
}
