//! End-to-end reset, authorization, mid-turn queueing, and timeout-withdrawal
//! tests exercising the real `ChatDelivery` + `ChatService` over an in-process
//! mock `boss-agent-host` socket.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, CredentialRedactor, Generation, GenerationStore, HostEndpoint, IntentRecordKind,
    ServiceConfig, ServiceTuning, WireRecord, WithdrawReason, read_intent_file_if_exists,
};
use boss_engine_coordinator_chat_mock_host::MockHost;
use boss_engine_runtime::coordinator_tmux::chat_backend::{ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult};
use boss_engine_runtime::coordinator_tmux::chat_delivery::{
    AUTHORIZATION_MARKER_PREFIX, RESET_REQUEST_MARKER_PREFIX, extract_reset_request_id,
};
use boss_engine_runtime::coordinator_tmux::reset_handoff::{DELIVERY_FAILED_PREFIX, is_request_pending_for};
use boss_protocol::{CoordinatorBackend, CoordinatorChatOperation, CoordinatorRecreateReason};

use super::*;

fn initial_session_wire() -> Vec<WireRecord> {
    boss_engine_coordinator_chat_mock_host::session_established_records("sess-chat-1")
}

pub(super) struct OkPreflight;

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

/// Isolated in-process chat-backend reset fixture: a live `TestServer`, mock
/// agent host, and coordinator tmux runner.
///
/// Constructed via `chat_fixture` rather than the generated builder —
/// `#[derive(bon::Builder)]` is present solely to satisfy the project's
/// giant-struct convention.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ChatFixture {
    pub(super) state: TestServer,
    pub(super) sink: Arc<SessionSink>,
    pub(super) runner: Arc<LiveCoordinatorRunner>,
    pub(super) session_dir: PathBuf,
    pub(super) generation: Generation,
    pub(super) host: MockHost,
    _replacement_host: MockHost,
    _dir: tempfile::TempDir,
}

pub(super) async fn chat_fixture(
    handoff_timeout: Duration,
    delivery_timeout: Duration,
    auto_reply: bool,
) -> ChatFixture {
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
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, auto_reply);

    let repl_sock_dir = temp.path().join("sock-2");
    std::fs::create_dir_all(&repl_sock_dir).unwrap();
    let replacement_host = MockHost::start(&repl_sock_dir, temp.path().join("repl-wire.jsonl"), Vec::new(), true);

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
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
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
            expected_write_id: None,
            mutation: None,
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
                active_thread_id: None,
                queue_only: false,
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
            expected_write_id: None,
            mutation: None,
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
                active_thread_id: None,
                queue_only: false,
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
            .coordinator
            .reset_in_flight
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
                active_thread_id: None,
                queue_only: false,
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
                active_thread_id: None,
                queue_only: false,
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
            .coordinator
            .authorization_delivery_pending
            .lock()
            .unwrap()
            .is_empty()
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

#[tokio::test]
async fn chat_idle_auto_upgrade_replaces_coordinator_with_fresh_handoff_and_appends_notice() {
    use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade, handle_report_coordinator_draft_state,
        run_idle_auto_upgrade_if_due,
    };

    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;

    // Non-app session draft report must be ignored.
    let rogue_sink = make_session_sink();
    let mut rogue_ctx = dispatch(&f.state, &rogue_sink, "draft-rogue");
    rogue_ctx.session_id = "session-rogue".to_owned();
    handle_report_coordinator_draft_state(
        rogue_ctx,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: false },
    )
    .await;
    assert_eq!(f.state.coordinator_has_draft(), None);

    // Registered app session explicitly reports no composer draft.
    let mut app_ctx = dispatch(&f.state, &f.sink, "draft-app");
    app_ctx.session_id = "session-app".to_owned();
    handle_report_coordinator_draft_state(
        app_ctx,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: false },
    )
    .await;
    assert_eq!(f.state.coordinator_has_draft(), Some(false));

    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let tmux = f.state.tmux_from_program("/nonexistent/tmux".into()).unwrap();
    let pending = PendingCoordinatorUpgrade {
        claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
        adapter: None,
    };
    let t0 = std::time::Instant::now();
    // First pass starts the idle window without triggering.
    assert!(
        !run_idle_auto_upgrade_if_due(
            &f.state,
            &tmux,
            &record,
            &pending,
            t0,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    // At threshold, auto-upgrade fires and requests a fresh handoff.
    let state_clone = f.state.clone();
    let tmux_clone = tmux.clone();
    let record_clone = record.clone();
    let pending_clone = pending.clone();
    let upgrade_task = tokio::spawn(async move {
        run_idle_auto_upgrade_if_due(
            &state_clone,
            &tmux_clone,
            &record_clone,
            &pending_clone,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        )
        .await
    });

    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompts:?}");

    // Coordinator writes a fresh handoff.
    let write_sink = make_session_sink();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&f.state, &write_sink, "write-auto-upgrade");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    let auth = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- fresh handoff before idle auto-upgrade".to_owned(),
            authorization: auth,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));

    // Finish the handoff prompt's turn so the session is quiescent before replacement.
    f.host.finish_prompt(prompts[0].0);

    // App receives AttachCoordinatorPane for the upgraded session.
    let (request_id, attach) = loop {
        let (_, event) = next_event(&f.sink).await;
        if let FrontendEvent::EngineRequest {
            request_id,
            request: EngineToAppRequest::AttachCoordinatorPane(attach),
        } = event
        {
            break (request_id, attach);
        }
    };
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

    assert!(upgrade_task.await.unwrap(), "idle auto-upgrade should succeed");

    // Brief records the AutoUpgrade start reason and fresh handoff.
    let brief = std::fs::read_to_string(
        f.session_dir
            .join(".claude")
            .join(boss_engine_runtime::coordinator_handoff::START_BRIEF_FILENAME),
    )
    .unwrap();
    assert!(brief.contains("automatically upgraded"), "{brief}");
    assert!(brief.contains("HANDOFF PRESENT:"), "{brief}");

    // New chat service holds the durable one-line system notice in fetch()
    // even when fetching after the latest wire seq.
    let new_service = f
        .state
        .live_coordinator_chat_service()
        .expect("new chat service installed");
    let fetched = new_service.fetch(u64::MAX).await.unwrap();
    let notice = fetched.items.iter().find_map(|item| match &item.kind {
        boss_protocol::CoordinatorChatItemKind::Notice(n)
            if n.notice_kind == boss_protocol::CoordinatorChatNoticeKind::Info =>
        {
            Some(n)
        }
        _ => None,
    });
    let notice = notice.expect("upgraded session must include durable Info notice");
    assert_eq!(
        notice.text,
        "Coordinator upgraded automatically from 2.1.300 to 2.1.337 while idle."
    );

    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_idle_auto_upgrade_aborts_without_force_kill_when_no_fresh_handoff_written() {
    use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade, handle_report_coordinator_draft_state,
        run_idle_auto_upgrade_if_due,
    };

    let f = chat_fixture(Duration::from_millis(120), Duration::from_secs(5), false).await;

    let mut app_ctx = dispatch(&f.state, &f.sink, "draft-app");
    app_ctx.session_id = "session-app".to_owned();
    handle_report_coordinator_draft_state(
        app_ctx,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: false },
    )
    .await;

    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let tmux = f.state.tmux_from_program("/nonexistent/tmux".into()).unwrap();
    let pending = PendingCoordinatorUpgrade {
        claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
        adapter: None,
    };
    let t0 = std::time::Instant::now();
    assert!(
        !run_idle_auto_upgrade_if_due(
            &f.state,
            &tmux,
            &record,
            &pending,
            t0,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    // Grace expires without any handoff write -> must abort without replacing.
    let succeeded = run_idle_auto_upgrade_if_due(
        &f.state,
        &tmux,
        &record,
        &pending,
        t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
    )
    .await;
    assert!(!succeeded, "auto-upgrade must abort when no fresh handoff was written");
    assert!(f.runner.position("if-shell").is_none());
    assert!(f.runner.position("new-session").is_none());
    assert_eq!(
        f.state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        TOKEN,
        "running session must remain untouched"
    );
    assert!(
        !f.state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    );

    // Same idle window must NOT retry immediately.
    assert!(
        !run_idle_auto_upgrade_if_due(
            &f.state,
            &tmux,
            &record,
            &pending,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD + Duration::from_secs(30),
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        )
        .await
    );

    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_idle_auto_upgrade_blocked_by_draft_disconnect_or_active_turn() {
    use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade, evaluate_idle_auto_upgrade_at,
        handle_report_coordinator_draft_state,
    };

    let f = chat_fixture(Duration::from_secs(5), Duration::from_secs(5), false).await;
    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let pending = PendingCoordinatorUpgrade {
        claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
        adapter: None,
    };
    let t0 = std::time::Instant::now();
    let t_due = t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD;

    // 1. Draft unreported (None) -> not idle.
    assert!(
        !evaluate_idle_auto_upgrade_at(&f.state, &record, &pending, t0, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD).await
    );
    assert!(
        !evaluate_idle_auto_upgrade_at(
            &f.state,
            &record,
            &pending,
            t_due,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    // 2. Draft present (Some(true)) -> not idle.
    let mut app_ctx = dispatch(&f.state, &f.sink, "draft-true");
    app_ctx.session_id = "session-app".to_owned();
    handle_report_coordinator_draft_state(
        app_ctx,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: true },
    )
    .await;
    assert!(
        !evaluate_idle_auto_upgrade_at(&f.state, &record, &pending, t0, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD).await
    );
    assert!(
        !evaluate_idle_auto_upgrade_at(
            &f.state,
            &record,
            &pending,
            t_due,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    // 3. Draft cleared (Some(false)), but active turn in flight -> not idle.
    let mut app_ctx2 = dispatch(&f.state, &f.sink, "draft-false");
    app_ctx2.session_id = "session-app".to_owned();
    handle_report_coordinator_draft_state(
        app_ctx2,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: false },
    )
    .await;
    let chat_sink = make_session_sink();
    crate::app::coordinator_chat::handle_coordinator_chat(
        dispatch(&f.state, &chat_sink, "send-op"),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                active_thread_id: None,
                queue_only: false,
                text: "active turn".to_owned(),
                client_message_id: "op-active-1".to_owned(),
                attachments: vec![],
            },
        },
    )
    .await;
    let first = f.host.wait_for_prompt_count(1).await;
    assert!(
        !evaluate_idle_auto_upgrade_at(&f.state, &record, &pending, t0, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD).await
    );
    assert!(
        !evaluate_idle_auto_upgrade_at(
            &f.state,
            &record,
            &pending,
            t_due,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );
    f.host.finish_prompt(first[0].0);

    // 4. App disconnect clears draft state to None -> not idle.
    f.state.drop_app_session_if_matches("session-app").await;
    assert_eq!(f.state.coordinator_has_draft(), None);
    assert!(
        !evaluate_idle_auto_upgrade_at(&f.state, &record, &pending, t0, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD).await
    );
    assert!(
        !evaluate_idle_auto_upgrade_at(
            &f.state,
            &record,
            &pending,
            t_due,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_idle_auto_upgrade_aborts_when_handoff_turn_stays_open_after_write() {
    use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade, handle_report_coordinator_draft_state,
        run_idle_auto_upgrade_if_due,
    };

    let f = chat_fixture(Duration::from_millis(200), Duration::from_secs(5), false).await;

    let mut app_ctx = dispatch(&f.state, &f.sink, "draft-app");
    app_ctx.session_id = "session-app".to_owned();
    handle_report_coordinator_draft_state(
        app_ctx,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: false },
    )
    .await;

    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let tmux = f.state.tmux_from_program("/nonexistent/tmux".into()).unwrap();
    let pending = PendingCoordinatorUpgrade {
        claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
        adapter: None,
    };
    let t0 = std::time::Instant::now();
    assert!(
        !run_idle_auto_upgrade_if_due(
            &f.state,
            &tmux,
            &record,
            &pending,
            t0,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    let state_clone = f.state.clone();
    let tmux_clone = tmux.clone();
    let record_clone = record.clone();
    let pending_clone = pending.clone();
    let upgrade_task = tokio::spawn(async move {
        run_idle_auto_upgrade_if_due(
            &state_clone,
            &tmux_clone,
            &record_clone,
            &pending_clone,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        )
        .await
    });

    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompts:?}");

    // Coordinator writes a fresh handoff, but holds its turn open past grace.
    let write_sink = make_session_sink();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&f.state, &write_sink, "write-open-turn");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    let auth = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- handoff written while turn stays active".to_owned(),
            authorization: auth,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));

    // Must abort rather than killing the active handoff turn.
    assert!(
        !upgrade_task.await.unwrap(),
        "auto-upgrade must abort when the handoff turn stays open"
    );
    assert!(f.runner.position("if-shell").is_none());
    assert!(f.runner.position("new-session").is_none());
    assert_eq!(
        f.state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        TOKEN,
        "running generation must remain untouched"
    );
    assert_eq!(
        f.state
            .live_coordinator_chat_service()
            .expect("original chat service must remain installed")
            .generation_id(),
        f.generation.id(),
    );

    f.host.finish_prompt(prompts[0].0);
    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_idle_auto_upgrade_aborts_without_losing_operator_message_sent_during_handoff() {
    use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade, handle_report_coordinator_draft_state,
        run_idle_auto_upgrade_if_due,
    };

    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;

    let mut app_ctx = dispatch(&f.state, &f.sink, "draft-app");
    app_ctx.session_id = "session-app".to_owned();
    handle_report_coordinator_draft_state(
        app_ctx,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: false },
    )
    .await;

    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let tmux = f.state.tmux_from_program("/nonexistent/tmux".into()).unwrap();
    let pending = PendingCoordinatorUpgrade {
        claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
        adapter: None,
    };
    let t0 = std::time::Instant::now();
    assert!(
        !run_idle_auto_upgrade_if_due(
            &f.state,
            &tmux,
            &record,
            &pending,
            t0,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    let state_clone = f.state.clone();
    let tmux_clone = tmux.clone();
    let record_clone = record.clone();
    let pending_clone = pending.clone();
    let upgrade_task = tokio::spawn(async move {
        run_idle_auto_upgrade_if_due(
            &state_clone,
            &tmux_clone,
            &record_clone,
            &pending_clone,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        )
        .await
    });

    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompts:?}");

    // Operator sends a message while the handoff prompt is in flight.
    let mut chat_ctx = dispatch(&f.state, &f.sink, "send-during-handoff");
    chat_ctx.session_id = "session-app".to_owned();
    crate::app::coordinator_chat::handle_coordinator_chat(
        chat_ctx,
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                active_thread_id: None,
                queue_only: false,
                text: "please check prod before upgrading".to_owned(),
                client_message_id: "op-during-handoff-1".to_owned(),
                attachments: vec![],
            },
        },
    )
    .await;
    assert!(matches!(
        next_event(&f.sink).await.1,
        FrontendEvent::CoordinatorChatResult { .. }
    ));

    // Coordinator writes the handoff and finishes the handoff turn.
    let write_sink = make_session_sink();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&f.state, &write_sink, "write-during-op");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    let auth = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- handoff written while operator queued a message".to_owned(),
            authorization: auth,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));
    f.host.finish_prompt(prompts[0].0);

    // Auto-upgrade must see the operator's queued/active turn and abort cleanly.
    assert!(
        !upgrade_task.await.unwrap(),
        "auto-upgrade must abort when an operator message arrived during handoff"
    );
    assert!(f.runner.position("if-shell").is_none());
    assert!(f.runner.position("new-session").is_none());
    assert_eq!(
        f.state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        TOKEN,
        "running generation must remain untouched"
    );
    assert_eq!(
        f.state
            .live_coordinator_chat_service()
            .expect("original chat service must remain installed")
            .generation_id(),
        f.generation.id(),
    );

    // The operator message must be delivered intact to the existing generation.
    let all_prompts = f.host.wait_for_prompt_count(2).await;
    assert_eq!(all_prompts[1].1, "please check prod before upgrading");
    f.host.finish_prompt(all_prompts[1].0);
    f.state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn chat_idle_auto_upgrade_aborts_when_desired_backend_switches_to_terminal() {
    use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade, handle_report_coordinator_draft_state,
        run_idle_auto_upgrade_if_due,
    };

    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;

    let mut app_ctx = dispatch(&f.state, &f.sink, "draft-app");
    app_ctx.session_id = "session-app".to_owned();
    handle_report_coordinator_draft_state(
        app_ctx,
        FrontendRequest::ReportCoordinatorDraftState { has_draft: false },
    )
    .await;

    let record = f.state.work_db.coordinator_tmux_record().unwrap().unwrap();
    let tmux = f.state.tmux_from_program("/nonexistent/tmux".into()).unwrap();
    let pending = PendingCoordinatorUpgrade {
        claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
        adapter: None,
    };
    let t0 = std::time::Instant::now();
    assert!(
        !run_idle_auto_upgrade_if_due(
            &f.state,
            &tmux,
            &record,
            &pending,
            t0,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD
        )
        .await
    );

    let state_clone = f.state.clone();
    let tmux_clone = tmux.clone();
    let record_clone = record.clone();
    let pending_clone = pending.clone();
    let upgrade_task = tokio::spawn(async move {
        run_idle_auto_upgrade_if_due(
            &state_clone,
            &tmux_clone,
            &record_clone,
            &pending_clone,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        )
        .await
    });

    let prompts = f.host.wait_for_prompt_count(1).await;
    assert!(prompts[0].1.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompts:?}");

    // Flip the native-chat feature flag off while the handoff is in flight.
    f.state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG, false)
        .unwrap();

    let write_sink = make_session_sink();
    f.state.set_boss_pid(std::process::id() as libc::pid_t);
    let mut write_dispatch = dispatch(&f.state, &write_sink, "write-backend-flip");
    write_dispatch.peer_pid = Some(std::process::id() as libc::pid_t);
    let auth = f.state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    coordinator_handoff::handle_set_coordinator_handoff(
        write_dispatch,
        FrontendRequest::SetCoordinatorHandoff {
            body: "- handoff before backend flip".to_owned(),
            authorization: auth,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    assert!(matches!(
        next_event(&write_sink).await.1,
        FrontendEvent::CoordinatorHandoffSet { .. }
    ));
    f.host.finish_prompt(prompts[0].0);

    // Must abort instead of silently migrating the coordinator to Terminal.
    assert!(
        !upgrade_task.await.unwrap(),
        "auto-upgrade must abort when desired backend changed away from Chat"
    );
    assert!(f.runner.position("if-shell").is_none());
    assert!(f.runner.position("new-session").is_none());
    assert_eq!(
        f.state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
        TOKEN,
    );
    assert_eq!(
        f.state.work_db.coordinator_tmux_record().unwrap().unwrap().backend,
        CoordinatorBackend::Chat,
    );

    f.state.clear_coordinator_chat_service().await;
}

fn main_instance() -> boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId {
    boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId::parse("main").unwrap()
}

#[tokio::test]
async fn remote_recreate_of_main_is_refused_while_another_reset_runs() {
    let f = chat_fixture(Duration::from_secs(5), Duration::from_secs(5), true).await;
    f.state
        .coordinator
        .reset_in_flight
        .store(true, std::sync::atomic::Ordering::Release);

    let error = f
        .state
        .recreate_coordinator_instance(&main_instance(), f.generation.id())
        .await
        .unwrap_err();

    assert!(error.to_string().contains("already in progress"), "{error:#}");
    assert!(f.runner.position("new-session").is_none());
}

#[tokio::test]
async fn remote_recreate_of_main_outlives_a_caller_that_goes_away() {
    let f = chat_fixture(Duration::from_secs(5), Duration::from_secs(5), false).await;
    let instance = main_instance();
    tokio::select! {
        result = f.state.recreate_coordinator_instance(&instance, f.generation.id()) => {
            panic!("the replacement must still be waiting for the handoff: {:?}", result.map(drop));
        }
        // The handoff request reached the agent, so the replacement is under
        // way. Returning from here drops the caller's future.
        _ = f.host.wait_for_prompt_count(1) => {}
    }

    assert!(
        f.state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire),
        "the replacement must keep running after its caller is dropped"
    );
}

#[tokio::test]
async fn with_the_handoff_switch_off_remote_recreate_of_main_asks_for_no_handoff() {
    let f = chat_fixture(Duration::from_secs(5), Duration::from_secs(5), false).await;
    f.state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_RECREATE_HANDOFF_FLAG, false)
        .unwrap();

    // Whether the new session comes up is the Ensure path's business.
    let _ = f
        .state
        .recreate_coordinator_instance(&main_instance(), f.generation.id())
        .await;

    assert!(f.runner.position("if-shell").is_some(), "the old session is stopped");
    assert!(
        f.host.wait_for_prompt_count(0).await.is_empty(),
        "no handoff request may be sent"
    );
}
