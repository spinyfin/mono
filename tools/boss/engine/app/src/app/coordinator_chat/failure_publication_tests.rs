use super::super::subscriptions::handle_subscribe;
use super::super::tests::{make_session_sink, test_server_state, test_server_state_with_overrides};
use super::*;
use crate::app::ServerStateOverrides;
use boss_protocol::CoordinatorChatOperation;
use std::time::Duration;

#[tokio::test]
async fn concurrent_attach_and_supervisor_share_one_installed_generation() {
    use boss_engine_coordinator_chat::{
        CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (state, dir) = test_server_state();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let (snapshot_taken, snapshot_received) = tokio::sync::oneshot::channel();
    let (finish_start, finish_received) = tokio::sync::oneshot::channel();
    let attach = {
        let state = state.clone();
        let starts = starts.clone();
        let generation = generation.clone();
        tokio::spawn(async move {
            let guard = state.coordinator.tmux_lock.lock().await;
            assert!(state.coordinator_chat_launch_context(&guard).live_service.is_none());
            snapshot_taken.send(()).unwrap();
            finish_received.await.unwrap();
            starts.fetch_add(1, Ordering::SeqCst);
            let service = ChatService::start(ServiceConfig {
                endpoint: HostEndpoint {
                    socket_path: generation.dir().join("absent.sock"),
                    peer_pid: std::process::id() as i32,
                },
                generation,
                redactor: CredentialRedactor::none(),
                tuning: ServiceTuning::default(),
            })
            .await
            .unwrap();
            state.install_coordinator_chat_service(service, &guard).await;
        })
    };
    snapshot_received.await.unwrap();
    // The supervisor is deterministically queued while attach owns a
    // snapshot with no service; it cannot take that same stale snapshot.
    assert!(state.coordinator.tmux_lock.try_lock().is_err());
    let supervisor = {
        let state = state.clone();
        let expected = generation.id().to_owned();
        tokio::spawn(async move {
            let guard = state.coordinator.tmux_lock.lock().await;
            let context = state.coordinator_chat_launch_context(&guard);
            assert_eq!(context.live_service.unwrap().generation_id(), expected);
        })
    };
    finish_start.send(()).unwrap();
    attach.await.unwrap();
    supervisor.await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    let guard = state.coordinator.tmux_lock.lock().await;
    let context = state.coordinator_chat_launch_context(&guard);
    context
        .replacement_observer
        .unwrap()
        .replacing(ChatReplacementCause::Unhealthy {
            reason: "Claude child exited unexpectedly".to_owned(),
            auth_state: CoordinatorChatAuthState::Unknown,
        })
        .await;
    tokio::task::yield_now().await;
    assert_eq!(
        state.coordinator_chat_failure_reason().as_deref(),
        Some("Claude child exited unexpectedly")
    );
    assert!(state.coordinator_chat_launch_context(&guard).live_service.is_none());
    state.clear_coordinator_chat_service().await;
}

fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, session_id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id(session_id)
        .request_id("req-1")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

#[tokio::test]
async fn recorded_chat_failure_publishes_failed_state_on_topic_and_surfaces_in_not_running() {
    let (server_state, _dir) = test_server_state();
    let app_sink = make_session_sink();
    server_state
        .register_app_session("session-app".into(), app_sink.clone())
        .await;
    server_state
        .topic_broker
        .register_session("session-app", app_sink.clone())
        .await;

    handle_subscribe(
        dispatch(&server_state, &app_sink, "session-app"),
        boss_protocol::rpc::Subscribe {
            topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
        },
    )
    .await;
    let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
    assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

    server_state
        .record_coordinator_chat_failure(
            "Claude login required: run claude login".to_owned(),
            CoordinatorChatAuthState::Unauthenticated,
        )
        .await;

    let pushed = app_sink.next().await.expect("topic failure push").payload;
    match pushed {
        FrontendEvent::TopicEvent {
            topic,
            event:
                TopicEventPayload::CoordinatorChat {
                    update: CoordinatorChatTopicUpdate::State { state },
                    ..
                },
            ..
        } => {
            assert_eq!(topic, TOPIC_COORDINATOR_CHAT);
            assert_eq!(
                state.phase,
                CoordinatorChatConnectionPhase::Failed {
                    reason: "Claude login required: run claude login".to_owned(),
                }
            );
            assert_eq!(state.auth_state, CoordinatorChatAuthState::Unauthenticated);
        }
        other => panic!("expected Failed CoordinatorChat topic state push, got {other:?}"),
    }

    let rpc_sink = make_session_sink();
    handle_coordinator_chat(
        dispatch(&server_state, &rpc_sink, "session-app"),
        boss_protocol::rpc::CoordinatorChat {
            operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
        },
    )
    .await;
    rpc_sink.close();
    match rpc_sink.next().await.expect("rpc response").payload {
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
        } => {
            assert_eq!(reason, "Claude login required: run claude login");
        }
        other => panic!("expected BackendNotRunning with failure reason, got {other:?}"),
    }
}

#[tokio::test]
async fn operator_confirmed_replacement_does_not_publish_failed() {
    let (server_state, dir) = test_server_state();
    let app_sink = make_session_sink();
    server_state
        .register_app_session("session-app".into(), app_sink.clone())
        .await;
    server_state
        .topic_broker
        .register_session("session-app", app_sink.clone())
        .await;
    handle_subscribe(
        dispatch(&server_state, &app_sink, "session-app"),
        boss_protocol::rpc::Subscribe {
            topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
        },
    )
    .await;
    let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
    assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

    let generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let metadata = super::super::coordinator_history::live_session_metadata(&server_state, generation.id());
    let item = boss_protocol::CoordinatorChatItem {
        id: "reply".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 1000,
        kind: boss_protocol::CoordinatorChatItemKind::Message(
            boss_protocol::CoordinatorChatMessageItem::builder()
                .role(boss_protocol::CoordinatorChatMessageRole::Coordinator)
                .text("Before replacement")
                .build(),
        ),
    };
    super::super::coordinator_history::archive_live_items_blocking(
        &server_state.work_db,
        server_state.conversation_redactor().as_ref(),
        &metadata,
        None,
        None,
        &[item],
        &std::collections::HashMap::new(),
    )
    .unwrap();
    assert!(
        server_state
            .work_db
            .fetch_coordinator_history_page(None, None, 50)
            .unwrap()
            .session_dividers[0]
            .ended_at_ms
            .is_none()
    );
    let service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
        endpoint: boss_engine_coordinator_chat::HostEndpoint {
            socket_path: generation.dir().join("absent.sock"),
            peer_pid: std::process::id() as i32,
        },
        generation,
        redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
        tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
    })
    .await
    .unwrap();
    {
        let guard = server_state.coordinator.tmux_lock.lock().await;
        server_state.install_coordinator_chat_service(service, &guard).await;
    }
    let guard = server_state.coordinator.tmux_lock.lock().await;
    server_state
        .coordinator_chat_launch_context(&guard)
        .replacement_observer
        .unwrap()
        .replacing(ChatReplacementCause::OperatorConfirmed)
        .await;
    tokio::task::yield_now().await;
    assert!(
        server_state
            .work_db
            .fetch_coordinator_history_page(None, None, 50)
            .unwrap()
            .session_dividers[0]
            .ended_at_ms
            .is_some()
    );

    assert!(
        server_state.coordinator_chat_failure_reason().is_none(),
        "operator reset must not record a Failed reason"
    );
    assert!(
        server_state
            .coordinator_chat_launch_context(&guard)
            .live_service
            .is_none()
    );
    if let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(50), app_sink.next()).await {
        panic!("operator reset must not publish a chat topic event, got {event:?}");
    }

    let rpc_sink = make_session_sink();
    handle_coordinator_chat(
        dispatch(&server_state, &rpc_sink, "session-app"),
        boss_protocol::rpc::CoordinatorChat {
            operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
        },
    )
    .await;
    rpc_sink.close();
    match rpc_sink.next().await.expect("rpc response").payload {
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
        } => {
            assert_eq!(reason, NOT_RUNNING);
        }
        other => panic!("expected BackendNotRunning without a reset token, got {other:?}"),
    }
    server_state.clear_coordinator_chat_service().await;
}

#[tokio::test]
async fn login_required_replacement_keeps_unauthenticated_auth_state() {
    let (server_state, _dir) = test_server_state();
    let app_sink = make_session_sink();
    server_state
        .register_app_session("session-app".into(), app_sink.clone())
        .await;
    server_state
        .topic_broker
        .register_session("session-app", app_sink.clone())
        .await;
    handle_subscribe(
        dispatch(&server_state, &app_sink, "session-app"),
        boss_protocol::rpc::Subscribe {
            topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
        },
    )
    .await;
    let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
    assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

    let guard = server_state.coordinator.tmux_lock.lock().await;
    server_state
        .coordinator_chat_launch_context(&guard)
        .replacement_observer
        .unwrap()
        .replacing(ChatReplacementCause::Unhealthy {
            reason: "Claude login required".to_owned(),
            auth_state: CoordinatorChatAuthState::Unauthenticated,
        })
        .await;

    let pushed = app_sink.next().await.expect("topic failure push").payload;
    match pushed {
        FrontendEvent::TopicEvent {
            topic,
            event:
                TopicEventPayload::CoordinatorChat {
                    update: CoordinatorChatTopicUpdate::State { state },
                    ..
                },
            ..
        } => {
            assert_eq!(topic, TOPIC_COORDINATOR_CHAT);
            assert_eq!(
                state.phase,
                CoordinatorChatConnectionPhase::Failed {
                    reason: "Claude login required".to_owned(),
                }
            );
            assert_eq!(state.auth_state, CoordinatorChatAuthState::Unauthenticated);
        }
        other => panic!("expected Failed CoordinatorChat topic state push, got {other:?}"),
    }
}

async fn sole_handoff_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(sink.next().await.is_none(), "handler must send exactly one response");
    response
}

fn handoff_dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, peer_pid: libc::pid_t) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-handoff")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .peer_pid(peer_pid)
        .build()
}

async fn send_handoff_write(
    state: &Arc<ServerState>,
    peer_pid: libc::pid_t,
    body: &str,
    authorization: &str,
    expected_write_id: Option<String>,
) -> FrontendEvent {
    let sink = make_session_sink();
    super::super::coordinator_handoff::handle_set_coordinator_handoff(
        handoff_dispatch(state, &sink, peer_pid),
        boss_protocol::rpc::SetCoordinatorHandoff {
            body: body.to_owned(),
            authorization: authorization.to_owned(),
            expected_write_id,
            mutation: None,
        },
    )
    .await;
    sole_handoff_response(&sink).await
}

#[tokio::test]
async fn secondary_instance_gets_coordinator_peer_class_and_cas_handoff_with_sibling_delta() {
    let (state, dir) = test_server_state();
    // Exercise the legacy v1 CAS and sibling-diff path with structured handoff disabled.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let self_pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(self_pid);
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "main-token", "opus", None)
        .unwrap();

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let secondary_pid = secondary_child.0.id() as libc::pid_t;
    let instance_id = "device:iphone-1";
    let generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("phone-chat"))
        .create()
        .unwrap();
    let generation_id = generation.id().to_owned();
    let intent_path = generation.intent_path();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            boss_work_db::CoordinatorSpawnTarget {
                instance_id,
                session_name: "boss-coordinator-dev_test",
                spawn_token: "phone-token",
            },
            ("opus", None),
            (boss_work_db::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (Some(generation_id.as_str()), None, Some("first_creation")),
        )
        .unwrap();
    state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
    assert_eq!(state.classify_peer(Some(secondary_pid)), PeerClass::Coordinator);
    assert_eq!(
        state.coordinator_instance_for_pid(Some(secondary_pid)).as_deref(),
        Some(instance_id)
    );
    assert!(state.authorize_rpc(RpcTier::BossOnly, Some(secondary_pid)));
    assert!(state.authorize_rpc(RpcTier::Coordinator, Some(secondary_pid)));

    let secondary_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
        endpoint: boss_engine_coordinator_chat::HostEndpoint {
            socket_path: generation.dir().join("absent.sock"),
            peer_pid: self_pid as i32,
        },
        generation,
        redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
        tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
    })
    .await
    .unwrap();
    state.set_live_coordinator_chat_service_for_instance(instance_id, Some(secondary_service));

    let main_auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    let phone_auth = state
        .work_db
        .coordinator_handoff_authorization_for_instance(instance_id)
        .unwrap()
        .unwrap();

    let first = match send_handoff_write(&state, self_pid, "- greyarea is down", &main_auth, None).await {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    };
    assert_eq!(first.writer_instance_id, "main");
    assert!(!first.write_id.is_empty());

    let intents = boss_engine_coordinator_chat::read_intent_file_if_exists(&intent_path).unwrap();
    assert!(
        intents.is_empty(),
        "a handoff write must never enqueue an engine prompt on a sibling: {intents:?}"
    );
    assert_eq!(
        state
            .work_db
            .coordinator_last_delivered_handoff_write_id(instance_id, "phone-token")
            .unwrap(),
        None,
        "CAS cursor must not advance until the sibling receives the delta on its next real input"
    );

    match send_handoff_write(&state, secondary_pid, "- no cursor overwrite", &phone_auth, None).await {
        FrontendEvent::CoordinatorHandoffConflict {
            current_write_id,
            current_body,
            ..
        } => {
            assert_eq!(current_write_id, first.write_id);
            assert_eq!(current_body, "- greyarea is down");
        }
        other => panic!("expected CAS conflict for a session with no delivery cursor, got {other:?}"),
    }

    match send_handoff_write(&state, secondary_pid, "- wrong cred", &main_auth, None).await {
        FrontendEvent::WorkError { message } => {
            assert!(message.contains("private session credential"), "{message}");
        }
        other => panic!("expected WorkError, got {other:?}"),
    }

    match send_handoff_write(
        &state,
        secondary_pid,
        "- stale mobile write",
        &phone_auth,
        Some("outdated-write-id".to_owned()),
    )
    .await
    {
        FrontendEvent::CoordinatorHandoffConflict {
            current_write_id,
            current_body,
            ..
        } => {
            assert_eq!(current_write_id, first.write_id);
            assert_eq!(current_body, "- greyarea is down");
        }
        other => panic!("expected CoordinatorHandoffConflict, got {other:?}"),
    }

    let second = match send_handoff_write(
        &state,
        secondary_pid,
        "- greyarea is down\n- mobile note",
        &phone_auth,
        Some(first.write_id.clone()),
    )
    .await
    {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    };
    assert_eq!(second.writer_instance_id, instance_id);
    assert_ne!(second.write_id, first.write_id);

    match send_handoff_write(&state, self_pid, "- main blind overwrite", &main_auth, None).await {
        FrontendEvent::CoordinatorHandoffConflict {
            current_write_id,
            current_body,
            ..
        } => {
            assert_eq!(current_write_id, second.write_id);
            assert_eq!(current_body, "- greyarea is down\n- mobile note");
        }
        other => panic!("expected implicit CAS conflict for stale main cursor, got {other:?}"),
    }

    let intents_before = boss_engine_coordinator_chat::read_intent_file_if_exists(&intent_path)
        .unwrap()
        .len();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_HANDOFF_CAS_FLAG, false)
        .unwrap();
    let third = match send_handoff_write(
        &state,
        self_pid,
        "- unconditional overwrite",
        &main_auth,
        Some("definitely-stale".to_owned()),
    )
    .await
    {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    };
    assert_eq!(third.body, "- unconditional overwrite");
    let intents_after = boss_engine_coordinator_chat::read_intent_file_if_exists(&intent_path)
        .unwrap()
        .len();
    assert_eq!(
        intents_after, intents_before,
        "kill switch off must skip sibling handoff delta injection"
    );

    let parsed_device_id = CoordinatorInstanceId::parse(instance_id).unwrap();
    let stop_err = state
        .stop_coordinator_instance(&parsed_device_id)
        .await
        .expect_err("tmux unavailable must fail instance teardown");
    assert!(
        stop_err.to_string().contains("tmux is unavailable"),
        "expected tmux unavailability error, got: {stop_err:#}"
    );
    assert!(state.live_coordinator_chat_service_for_instance(instance_id).is_none());
    assert_eq!(
        state.coordinator_instance_for_pid(Some(secondary_pid)).as_deref(),
        Some("main")
    );
    assert!(
        state
            .list_coordinator_instances()
            .iter()
            .any(|summary| summary.instance_id == instance_id),
        "failed teardown must leave instance metadata so the device stays listed"
    );
    drop(secondary_child);
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn sibling_implicit_write_conflicts_while_handoff_delta_send_is_unconfirmed() {
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let self_pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(self_pid);
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "main-token", "opus", None)
        .unwrap();

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let secondary_pid = secondary_child.0.id() as libc::pid_t;
    let instance_id = "device:iphone-2";
    let generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("phone-chat-2"))
        .create()
        .unwrap();
    let generation_id = generation.id().to_owned();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            boss_work_db::CoordinatorSpawnTarget {
                instance_id,
                session_name: "boss-coordinator-dev_c1",
                spawn_token: "phone-token-c1",
            },
            ("opus", None),
            (boss_work_db::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (Some(generation_id.as_str()), None, Some("first_creation")),
        )
        .unwrap();
    state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
    let secondary_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
        endpoint: boss_engine_coordinator_chat::HostEndpoint {
            socket_path: generation.dir().join("absent.sock"),
            peer_pid: self_pid as i32,
        },
        generation,
        redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
        tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
    })
    .await
    .unwrap();
    state.set_live_coordinator_chat_service_for_instance(instance_id, Some(secondary_service));
    let phone_auth = state
        .work_db
        .coordinator_handoff_authorization_for_instance(instance_id)
        .unwrap()
        .unwrap();
    let main_auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();

    let first = match send_handoff_write(&state, secondary_pid, "- phone seeded cursor", &phone_auth, None).await {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    };
    assert_eq!(
        state
            .work_db
            .coordinator_last_delivered_handoff_write_id(instance_id, "phone-token-c1")
            .unwrap()
            .as_deref(),
        Some(first.write_id.as_str())
    );

    let second = match send_handoff_write(
        &state,
        self_pid,
        "- main newer write",
        &main_auth,
        Some(first.write_id.clone()),
    )
    .await
    {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    };
    tokio::task::yield_now().await;
    assert_eq!(
        state
            .work_db
            .coordinator_last_delivered_handoff_write_id(instance_id, "phone-token-c1")
            .unwrap()
            .as_deref(),
        Some(first.write_id.as_str()),
        "mid-turn sibling must keep the previously delivered cursor until send is confirmed"
    );

    match send_handoff_write(&state, secondary_pid, "- stale implicit overwrite", &phone_auth, None).await {
        FrontendEvent::CoordinatorHandoffConflict {
            current_write_id,
            current_body,
            ..
        } => {
            assert_eq!(current_write_id, second.write_id);
            assert_eq!(current_body, "- main newer write");
        }
        other => panic!("expected implicit CAS conflict while delta send is unconfirmed, got {other:?}"),
    }
    drop(secondary_child);
    state.shutdown_coordinator_chat().await;
}

#[derive(Default)]
struct RecordingInbox {
    prompts: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery for RecordingInbox {
    async fn deliver(
        &self,
        _tmux: &boss_tmux::Tmux,
        _record: &boss_work_db::CoordinatorTmuxRecord,
        prompt: &str,
    ) -> anyhow::Result<()> {
        self.prompts.lock().expect("prompts").push(prompt.to_owned());
        Ok(())
    }
}

struct SilentTmux;

#[async_trait::async_trait]
impl boss_tmux::CommandRunner for SilentTmux {
    async fn run(
        &self,
        _program: &std::path::Path,
        _args: &[std::ffi::OsString],
        _cwd: Option<&std::path::Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        Ok(boss_tmux::CommandOutput {
            success: false,
            code: Some(1),
            stdout: String::new(),
            stderr: "session not found".to_owned(),
        })
    }
}

#[tokio::test]
async fn device_handoff_write_does_not_wake_terminal_backed_main() {
    let inbox = Arc::new(RecordingInbox::default());
    let tmux =
        boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", Arc::new(SilentTmux), boss_tmux::TEST_SOCKET_PATH)
            .unwrap();
    let (state, _dir) = test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .coordinator_handoff_delivery(
                inbox.clone() as Arc<dyn boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery>
            )
            .coordinator_tmux(tmux)
            .build(),
    );
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
        program: std::path::PathBuf::from("/usr/bin/tmux"),
    };
    let self_pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(self_pid);
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "main-token", "opus", None)
        .unwrap();

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let secondary_pid = secondary_child.0.id() as libc::pid_t;
    let instance_id = "device:iphone-3";
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            boss_work_db::CoordinatorSpawnTarget {
                instance_id,
                session_name: "boss-coordinator-dev_c2",
                spawn_token: "phone-token-c2",
            },
            ("opus", None),
            (boss_work_db::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (None, None, Some("first_creation")),
        )
        .unwrap();
    state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
    let phone_auth = state
        .work_db
        .coordinator_handoff_authorization_for_instance(instance_id)
        .unwrap()
        .unwrap();
    let main_auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();

    let written = match send_handoff_write(&state, secondary_pid, "- from the phone", &phone_auth, None).await {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        inbox.prompts.lock().expect("prompts").is_empty(),
        "terminal-backed main must not be woken by an unsolicited sibling handoff write"
    );
    assert_eq!(
        state
            .work_db
            .coordinator_last_delivered_handoff_write_id("main", "main-token")
            .unwrap(),
        None,
        "terminal-backed main cursor must remain unadvanced until it reads or merges the update"
    );
    match send_handoff_write(&state, self_pid, "- stale terminal write", &main_auth, None).await {
        FrontendEvent::CoordinatorHandoffConflict {
            current_write_id,
            current_body,
            ..
        } => {
            assert_eq!(current_write_id, written.write_id);
            assert_eq!(current_body, "- from the phone");
        }
        other => panic!("expected CoordinatorHandoffConflict on stale terminal write, got {other:?}"),
    }
    drop(secondary_child);
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn concurrent_authorization_deliveries_are_keyed_per_instance() {
    let tmux =
        boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", Arc::new(SilentTmux), boss_tmux::TEST_SOCKET_PATH)
            .unwrap();
    let (state, dir) = test_server_state_with_overrides(ServerStateOverrides::builder().coordinator_tmux(tmux).build());
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
        program: std::path::PathBuf::from("/usr/bin/tmux"),
    };
    let self_pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(self_pid);
    let main_generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("main-chat"))
        .create()
        .unwrap();
    let main_generation_id = main_generation.id().to_owned();
    let main_intent = main_generation.intent_path();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            "main-token",
            "opus",
            None,
            CoordinatorBackend::Chat,
            (Some(main_generation_id.as_str()), None, Some("first_creation")),
        )
        .unwrap();
    let main_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
        endpoint: boss_engine_coordinator_chat::HostEndpoint {
            socket_path: main_generation.dir().join("absent.sock"),
            peer_pid: self_pid as i32,
        },
        generation: main_generation,
        redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
        tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
    })
    .await
    .unwrap();
    state.set_live_coordinator_chat_service(Some(main_service));

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let secondary_pid = secondary_child.0.id() as libc::pid_t;
    let instance_id = "device:iphone-4";
    let phone_generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("phone-chat-4"))
        .create()
        .unwrap();
    let phone_generation_id = phone_generation.id().to_owned();
    let phone_intent = phone_generation.intent_path();
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            boss_work_db::CoordinatorSpawnTarget {
                instance_id,
                session_name: "boss-coordinator-dev_c4",
                spawn_token: "phone-token-c4",
            },
            ("opus", None),
            (boss_work_db::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (Some(phone_generation_id.as_str()), None, Some("first_creation")),
        )
        .unwrap();
    state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
    let phone_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
        endpoint: boss_engine_coordinator_chat::HostEndpoint {
            socket_path: phone_generation.dir().join("absent.sock"),
            peer_pid: self_pid as i32,
        },
        generation: phone_generation,
        redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
        tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
    })
    .await
    .unwrap();
    state.set_live_coordinator_chat_service_for_instance(instance_id, Some(phone_service));

    let main_delivery =
        super::super::coordinator_handoff::deliver_authorization_for_instance(state.clone(), "main", "test").await;
    assert!(main_delivery.requested, "{main_delivery:?}");
    let phone_delivery =
        super::super::coordinator_handoff::deliver_authorization_for_instance(state.clone(), instance_id, "test").await;
    assert!(phone_delivery.requested, "{phone_delivery:?}");
    assert!(
        !phone_delivery.detail.contains("main session"),
        "secondary delivery detail must not say main session: {}",
        phone_delivery.detail
    );

    let main_id = authorization_id_from_intents(&main_intent);
    let phone_id = authorization_id_from_intents(&phone_intent);
    assert_ne!(main_id, phone_id);

    assert!(verify_authorization(&state, self_pid, &main_id).await);
    assert!(verify_authorization(&state, secondary_pid, &phone_id).await);
    assert!(
        verify_authorization(&state, self_pid, &main_id).await,
        "main's pending delivery must survive a later secondary delivery"
    );
    drop(secondary_child);
    state.shutdown_coordinator_chat().await;
}

fn authorization_id_from_intents(path: &std::path::Path) -> String {
    let intents = boss_engine_coordinator_chat::read_intent_file_if_exists(path).unwrap();
    let blob = serde_json::to_string(&intents).unwrap();
    boss_engine_runtime::coordinator_tmux::chat_delivery::extract_authorization_id(&blob)
        .or_else(|| {
            blob.split("[Boss handoff authorization id=")
                .nth(1)
                .and_then(|rest| rest.split(']').next())
        })
        .expect("authorization id in intents")
        .to_owned()
}

async fn verify_authorization(state: &Arc<ServerState>, peer_pid: libc::pid_t, id: &str) -> bool {
    let sink = make_session_sink();
    super::super::coordinator_handoff::handle_verify_coordinator_reset_request(
        handoff_dispatch(state, &sink, peer_pid),
        boss_protocol::rpc::VerifyCoordinatorResetRequest {
            request_id: id.to_owned(),
            authorization: true,
        },
    )
    .await;
    match sole_handoff_response(&sink).await {
        FrontendEvent::CoordinatorResetRequestStatus { pending } => pending,
        other => panic!("expected CoordinatorResetRequestStatus, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_coordinator_instance_clears_metadata_after_verified_kill() {
    let tmux =
        boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", Arc::new(SilentTmux), boss_tmux::TEST_SOCKET_PATH)
            .unwrap();
    let (state, _dir) =
        test_server_state_with_overrides(ServerStateOverrides::builder().coordinator_tmux(tmux).build());
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
        program: std::path::PathBuf::from("/usr/bin/tmux"),
    };
    let instance_id = "device:iphone-5";
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            boss_work_db::CoordinatorSpawnTarget {
                instance_id,
                session_name: "boss-coordinator-dev_c5",
                spawn_token: "phone-token-c5",
            },
            ("opus", None),
            (boss_work_db::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (None, None, Some("first_creation")),
        )
        .unwrap();
    assert!(
        state
            .list_coordinator_instances()
            .iter()
            .any(|summary| summary.instance_id == instance_id)
    );
    let parsed = CoordinatorInstanceId::parse(instance_id).unwrap();
    state.stop_coordinator_instance(&parsed).await.unwrap();
    assert!(
        state
            .list_coordinator_instances()
            .iter()
            .all(|summary| summary.instance_id != instance_id),
        "successful teardown must tombstone instance metadata"
    );
}

#[derive(Default)]
struct RecordingTeardownTmux(std::sync::Mutex<Vec<Vec<std::ffi::OsString>>>);

#[async_trait::async_trait]
impl boss_tmux::CommandRunner for RecordingTeardownTmux {
    async fn run(
        &self,
        _program: &std::path::Path,
        args: &[std::ffi::OsString],
        _cwd: Option<&std::path::Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        self.0.lock().unwrap().push(args.to_vec());
        Ok(boss_tmux::CommandOutput {
            success: true,
            code: Some(0),
            stdout: if args.iter().any(|arg| arg == "show-environment") {
                "BOSS_SPAWN_TOKEN=phone-token-runtime-stop\n".to_owned()
            } else {
                String::new()
            },
            stderr: String::new(),
        })
    }
}

#[tokio::test]
async fn app_coordinator_runtime_stop_instance_clears_slot_metadata_and_tmux_session() {
    let runner = Arc::new(RecordingTeardownTmux::default());
    let tmux =
        boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
    let (state, _dir) =
        test_server_state_with_overrides(ServerStateOverrides::builder().coordinator_tmux(tmux).build());
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
        program: std::path::PathBuf::from("/usr/bin/tmux"),
    };
    let instance_id = "device:iphone-runtime-stop";
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            boss_work_db::CoordinatorSpawnTarget {
                instance_id,
                session_name: "boss-coordinator-dev_runtime_stop",
                spawn_token: "phone-token-runtime-stop",
            },
            ("opus", None),
            (boss_work_db::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (None, None, Some("first_creation")),
        )
        .unwrap();
    {
        let mut registry = state.coordinator.chat.lock().expect("coordinator_chat lock");
        registry.slot_mut(instance_id).pane_pid = Some(4242);
    }
    assert!(
        state
            .list_coordinator_instances()
            .iter()
            .any(|summary| summary.instance_id == instance_id)
    );
    let runtime = AppCoordinatorRuntime { state: state.clone() };
    boss_client_grpc::CoordinatorRuntime::stop_instance(&runtime, instance_id)
        .await
        .unwrap();
    assert!(
        state
            .list_coordinator_instances()
            .iter()
            .all(|summary| summary.instance_id != instance_id),
        "AppCoordinatorRuntime teardown must tombstone instance metadata"
    );
    assert!(
        state
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot(instance_id)
            .is_none(),
        "teardown must drop the registry slot"
    );
    assert!(state.live_coordinator_chat_service_for_instance(instance_id).is_none());
    let calls = runner.0.lock().unwrap();
    assert!(
        calls.iter().any(|args| args
            .iter()
            .any(|arg| arg == "kill-session -t '=boss-coordinator-dev_runtime_stop'")),
        "teardown must issue the verified session kill: {calls:?}"
    );
}

#[tokio::test]
async fn secondary_chat_store_root_does_not_fall_back_to_main() {
    let (state, _dir) = test_server_state();
    assert!(
        state
            .coordinator_chat_store_root_for_instance("not-an-instance")
            .is_none(),
        "invalid secondary instance ids must fail closed"
    );
    let device_root = state
        .coordinator_chat_store_root_for_instance("device:iphone-6")
        .expect("valid device instance must resolve an isolated store");
    let main_root = state.coordinator_chat_store_root();
    assert_ne!(
        Some(device_root.clone()),
        main_root,
        "secondary store root must not be main's generation store"
    );
    assert!(
        device_root
            .components()
            .any(|c| c.as_os_str() == "coordinator-instances"),
        "secondary store should live under coordinator-instances, got {}",
        device_root.display()
    );
}

#[tokio::test]
async fn remote_coordinator_instances_kill_switch_routes_to_main_and_blocks_spawn() {
    let (state, _dir) = test_server_state();
    let device_id = CoordinatorInstanceId::parse("device:iphone-9").unwrap();
    assert_eq!(state.resolve_remote_coordinator_instance(&device_id), device_id);

    state
        .feature_flags
        .set(boss_feature_flags::REMOTE_COORDINATOR_INSTANCES_FLAG, false)
        .unwrap();
    assert_eq!(
        state.resolve_remote_coordinator_instance(&device_id),
        CoordinatorInstanceId::Main
    );
    let err = state.ensure_coordinator_instance(&device_id).await.unwrap_err();
    assert!(
        err.to_string().contains("remote_coordinator_instances"),
        "expected kill-switch refusal, got: {err:#}"
    );
}
