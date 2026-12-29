use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::session_service::now_epoch_s;
use boss_client_grpc::{
    ClientServer, ClientServerStart, CoordinatorRuntime, EngineHealth, EngineStatus, RunningServer,
};
use boss_client_grpc_test_support::{TestRuntime, connect_unix};
use boss_engine_coordinator_chat::Direction;
use boss_feature_flags::{CLIENT_NETWORK_API_FLAG, FeatureFlagsStore, SECONDARY_IDLE_WATCH_FLAG};
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorChatToolStatus,
};
use boss_protocol_client::v1::{
    coordinator_service_client::CoordinatorServiceClient, session_service_client::SessionServiceClient, *,
};
use boss_work_db::{
    COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION, CoordinatorHistoryItemInput, CoordinatorHistorySessionInput,
    CoordinatorHistoryTurnInput, PRODUCT_SOURCE_UNSCOPED, WorkDb,
};
use futures::StreamExt;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;
use tonic::{
    Code, Request, Status,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _directory: tempfile::TempDir,
    runtime: Arc<TestRuntime>,
    store: ClientAuthStore,
    flags: Arc<FeatureFlagsStore>,
    server: RunningServer,
    coordinator: CoordinatorServiceClient<Channel>,
    session: SessionServiceClient<Channel>,
    remote_coordinator: CoordinatorServiceClient<Channel>,
    remote_session: SessionServiceClient<Channel>,
}

impl Fixture {
    async fn start() -> Self {
        let (directory, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db.clone()).unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(directory.path().join("flags.toml")));
        let (_status, receiver) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let runtime = TestRuntime::new(db);
        runtime.ensure_instance("main").await.unwrap();
        let tls = directory.path().join("tls");
        let server = ClientServer::start_with_coordinator(
            ClientServerStart::builder()
                .path(directory.path().join("engine.grpc.sock"))
                .config(
                    ClientApiConfig::builder()
                        .listen("127.0.0.1:0")
                        .tls_dir(tls.clone())
                        .build(),
                )
                .fixture(true)
                .auth(store.clone())
                .flags(flags.clone())
                .classify(Arc::new(|_| LocalPeerClass::Operator))
                .status(receiver)
                .coordinator(runtime.clone())
                .build(),
        )
        .await
        .unwrap();
        let local = connect_unix(&server.local_path).await;
        let ca = std::fs::read(tls.join("ca.pem")).unwrap();
        let remote = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
            .unwrap()
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            _directory: directory,
            runtime,
            store,
            flags,
            server,
            coordinator: CoordinatorServiceClient::new(local.clone()),
            session: SessionServiceClient::new(local),
            remote_coordinator: CoordinatorServiceClient::new(remote.clone()),
            remote_session: SessionServiceClient::new(remote),
        }
    }

    async fn pair(&mut self) -> RedeemPairingTokenResponse {
        let invite = self.store.create_invite("Phone", now_epoch_s()).unwrap();
        self.remote_session
            .redeem_pairing_token(RedeemPairingTokenRequest {
                pairing_token: invite.secret.encode(),
                device_name: "Phone".into(),
                client_platform: "ios".into(),
                client_version: "1".into(),
            })
            .await
            .unwrap()
            .into_inner()
    }
}

fn request<T>(value: T, token: Option<&str>) -> Request<T> {
    let mut request = Request::new(value);
    request.metadata_mut().insert("x-boss-wire-epoch", "1".parse().unwrap());
    if let Some(token) = token {
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    request
}

fn tiny_png() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bytes.extend(1u32.to_be_bytes());
    bytes.extend(1u32.to_be_bytes());
    bytes
}

async fn next_frame(stream: &mut tonic::Streaming<ConversationFrame>) -> ConversationFrame {
    tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("conversation stream stalled")
        .expect("stream closed")
        .expect("stream error")
}

async fn wait_item(stream: &mut tonic::Streaming<ConversationFrame>) -> ChatItem {
    loop {
        match next_frame(stream).await.body {
            Some(conversation_frame::Body::Item(item)) => return item,
            Some(
                conversation_frame::Body::CaughtUp(_)
                | conversation_frame::Body::Snapshot(_)
                | conversation_frame::Body::State(_)
                | conversation_frame::Body::Delta(_)
                | conversation_frame::Body::InProgress(_),
            ) => {}
            None => panic!("empty frame"),
        }
    }
}

async fn wait_permission(stream: &mut tonic::Streaming<ConversationFrame>) -> PermissionRequest {
    loop {
        if let Some(chat_item::Body::Permission(permission)) = wait_item(stream).await.body {
            return permission;
        }
    }
}

async fn wait_stream_status(stream: &mut tonic::Streaming<ConversationFrame>) -> Status {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
            Ok(Some(Err(status))) => return status,
            Ok(Some(Ok(_))) => {}
            Ok(None) => panic!("stream closed without a status"),
            Err(_) => panic!("conversation stream stalled waiting for termination"),
        }
    }
}

fn persist_history(db: &WorkDb, instance_id: &str, session_id: &str, ts: i64, text: &str) {
    let item = CoordinatorChatItem {
        id: "msg-1".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: ts as u64,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Operator)
                .text(text)
                .build(),
        ),
    };
    db.persist_coordinator_history_session(
        &CoordinatorHistorySessionInput::builder()
            .session_id(session_id)
            .instance_id(instance_id)
            .driver("claude")
            .source_key(session_id)
            .source_kind(COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION)
            .started_at_ms(ts)
            .generation_id(session_id)
            .build(),
        &[CoordinatorHistoryTurnInput::builder()
            .turn_uid(format!("{session_id}:turn:1"))
            .turn_seq(1)
            .product_source(PRODUCT_SOURCE_UNSCOPED.to_owned())
            .started_at_ms(ts)
            .ended_at_ms(ts + 10)
            .items(vec![
                CoordinatorHistoryItemInput::builder()
                    .item_uid(format!("{session_id}:msg-1"))
                    .item_id("msg-1")
                    .created_at_ms(ts)
                    .item_json(serde_json::to_string(&item).unwrap())
                    .item_kind("message")
                    .item_seq(1)
                    .searchable_text(text)
                    .build(),
            ])
            .build()],
    )
    .unwrap();
}

#[tokio::test]
async fn watch_on_a_reaped_secondary_serves_idle_without_spawning_until_ensured() {
    let mut fixture = Fixture::start().await;
    let instance_id = "device:lazy-watch";
    assert!(fixture.runtime.live(instance_id).await.unwrap().is_none());

    let mut stream = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: instance_id.into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();

    let idle = next_frame(&mut stream).await;
    assert!(
        idle.cursor.is_none(),
        "idle frames must not carry a cursor the client would resume from"
    );
    match idle.body {
        Some(conversation_frame::Body::State(state)) => {
            assert_eq!(state.phase, ConversationPhase::Idle as i32);
        }
        other => panic!("expected idle state, got {other:?}"),
    }
    let caught = next_frame(&mut stream).await;
    assert!(caught.cursor.is_none());
    assert!(matches!(caught.body, Some(conversation_frame::Body::CaughtUp(_))));
    assert!(
        fixture.runtime.live(instance_id).await.unwrap().is_none(),
        "opening WatchConversation must not spawn a secondary session"
    );

    let ensured = fixture.runtime.ensure_instance(instance_id).await.unwrap();
    let next = next_frame(&mut stream).await;
    match next.body {
        Some(conversation_frame::Body::Snapshot(_)) => {
            assert_eq!(next.cursor.unwrap().epoch_id, ensured.generation_id);
        }
        other => panic!("expected snapshot from the newly ensured session, got {other:?}"),
    }
}

#[tokio::test]
async fn idle_watch_resume_with_returned_cursor_is_accepted() {
    let mut fixture = Fixture::start().await;
    let instance_id = "device:idle-resume";
    let mut stream = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: instance_id.into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let first = next_frame(&mut stream).await;
    assert!(first.cursor.is_none());
    drop(stream);

    let mut resumed = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: instance_id.into(),
                resume_cursor: first.cursor,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let idle = next_frame(&mut resumed).await;
    assert!(idle.cursor.is_none());
    assert!(matches!(idle.body, Some(conversation_frame::Body::State(_))));
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn idle_watch_flag_off_spawns_the_secondary() {
    let mut fixture = Fixture::start().await;
    fixture.flags.set(SECONDARY_IDLE_WATCH_FLAG, false).unwrap();
    let instance_id = "device:spawn-on-watch";
    let mut stream = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: instance_id.into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let snapshot = next_frame(&mut stream).await;
    assert!(matches!(snapshot.body, Some(conversation_frame::Body::Snapshot(_))));
    assert!(
        fixture.runtime.live(instance_id).await.unwrap().is_some(),
        "disabling secondary_idle_watch must restore spawn-on-watch"
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn idle_watch_ends_when_the_device_is_revoked() {
    let mut fixture = Fixture::start().await;
    let paired = fixture.pair().await;
    let instance_id = format!("device:{}", paired.device_id);
    let mut stream = fixture
        .remote_coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: instance_id.clone(),
                resume_cursor: None,
                view_revision: 0,
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let idle = next_frame(&mut stream).await;
    assert!(idle.cursor.is_none());
    fixture
        .session
        .revoke_paired_device(request(
            RevokePairedDeviceRequest {
                device_id: paired.device_id.clone(),
            },
            None,
        ))
        .await
        .unwrap();
    let status = wait_stream_status(&mut stream).await;
    assert_eq!(status.code(), Code::Unauthenticated);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn idle_watch_ends_when_client_network_api_is_disabled() {
    let mut fixture = Fixture::start().await;
    let paired = fixture.pair().await;
    let instance_id = format!("device:{}", paired.device_id);
    let mut stream = fixture
        .remote_coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id,
                resume_cursor: None,
                view_revision: 0,
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let idle = next_frame(&mut stream).await;
    assert!(idle.cursor.is_none());
    fixture.flags.set(CLIENT_NETWORK_API_FLAG, false).unwrap();
    let status = wait_stream_status(&mut stream).await;
    assert_eq!(status.code(), Code::Unavailable);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn watch_send_and_concurrent_subscribers() {
    let mut fixture = Fixture::start().await;
    let mut first = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let snapshot = next_frame(&mut first).await;
    assert!(matches!(snapshot.body, Some(conversation_frame::Body::Snapshot(_))));
    let caught = next_frame(&mut first).await;
    assert!(matches!(caught.body, Some(conversation_frame::Body::CaughtUp(_))));

    let mut second = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let _ = next_frame(&mut second).await;
    let _ = next_frame(&mut second).await;

    let sent = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-1".into(),
                text: "hello from gRPC".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(sent.client_message_id, "cm-1");
    assert!(!sent.message_id.is_empty());
    assert!(!sent.generation_id.is_empty());

    let again = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-1".into(),
                text: "hello from gRPC".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(again.generation_id, sent.generation_id);
    assert_eq!(again.message_id, sent.message_id);

    let conflict = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-1".into(),
                text: "different".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), Code::AlreadyExists);

    async fn wait_item(stream: &mut tonic::Streaming<ConversationFrame>) -> ChatItem {
        loop {
            match next_frame(stream).await.body {
                Some(conversation_frame::Body::Item(item)) => return item,
                Some(conversation_frame::Body::CaughtUp(_) | conversation_frame::Body::Snapshot(_)) => {}
                Some(conversation_frame::Body::State(_) | conversation_frame::Body::Delta(_)) => {}
                Some(conversation_frame::Body::InProgress(_)) => {}
                None => panic!("empty frame"),
            }
        }
    }
    let item_a = wait_item(&mut first).await;
    let item_b = wait_item(&mut second).await;
    assert_eq!(item_a.id, item_b.id);
    assert_eq!(item_a.id, sent.message_id);

    let resume = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: Some(Cursor {
                    epoch_id: sent.generation_id.clone(),
                    seq: 0,
                }),
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut resume = resume;
    let replayed = next_frame(&mut resume).await;
    assert!(matches!(replayed.body, Some(conversation_frame::Body::Item(_))));
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn recreate_emits_epoch_changed_snapshot() {
    let mut fixture = Fixture::start().await;
    let listed = fixture
        .coordinator
        .list_instances(request(ListInstancesRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    let generation = listed.instances[0].generation_id.clone();
    let stale = fixture
        .coordinator
        .recreate_instance(request(
            RecreateInstanceRequest {
                instance_id: "main".into(),
                expected_generation_id: "not-this".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Code::FailedPrecondition);
    let recreated = fixture
        .coordinator
        .recreate_instance(request(
            RecreateInstanceRequest {
                instance_id: "main".into(),
                expected_generation_id: generation.clone(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_ne!(recreated.generation_id, generation);
    let mut watch = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: Some(Cursor {
                    epoch_id: generation,
                    seq: 1,
                }),
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    match next_frame(&mut watch).await.body {
        Some(conversation_frame::Body::Snapshot(snapshot)) => {
            assert_eq!(snapshot.reset_reason, ResetReason::EpochChanged as i32);
        }
        other => panic!("expected epoch-changed snapshot, got {other:?}"),
    }
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn upload_send_and_get_chat_image() {
    let mut fixture = Fixture::start().await;
    let png = tiny_png();
    let uploaded = fixture
        .coordinator
        .upload_chat_image(request(
            UploadChatImageRequest {
                instance_id: "main".into(),
                client_upload_id: "chip-1".into(),
                image: Some(InlineChatImage {
                    data: png.clone(),
                    mime_type: "image/png".into(),
                    filename: Some("shot.png".into()),
                }),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(uploaded.image_id, "upload-chip-1.image");
    let sent = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-img".into(),
                text: String::new(),
                images: vec![ChatImageInput {
                    source: Some(chat_image_input::Source::UploadedImageId(uploaded.image_id.clone())),
                }],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut stream = fixture
        .coordinator
        .get_chat_image(request(
            GetChatImageRequest {
                instance_id: "main".into(),
                generation_id: sent.generation_id,
                image_id: uploaded.image_id,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        bytes.extend_from_slice(&chunk.data);
        if chunk.eof {
            break;
        }
    }
    assert_eq!(bytes, png);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn permission_first_responder_cancel_and_stop() {
    let mut fixture = Fixture::start().await;
    let listed = fixture
        .coordinator
        .list_instances(request(ListInstancesRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    let generation = listed.instances[0].generation_id.clone();
    let mut watch = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let _ = next_frame(&mut watch).await;
    let _ = next_frame(&mut watch).await;
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);
    fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-perm".into(),
                text: "need permission".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap();
    host.wait_for_prompt_count(1).await;
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "session/request_permission",
        "params": {
            "sessionId": "sess-1",
            "toolCall": {
                "toolCallId": "toolu_1",
                "title": "touch x",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": "touch x"}
            },
            "options": [
                {"optionId": "allow-once", "name": "Yes", "kind": "allow_once"},
                {"optionId": "reject", "name": "No", "kind": "reject_once"}
            ]
        }
    }));
    let permission = wait_permission(&mut watch).await;
    assert_eq!(permission.request_id, "0");
    fixture
        .coordinator
        .answer_permission(request(
            AnswerPermissionRequest {
                instance_id: "main".into(),
                generation_id: generation.clone(),
                request_id: permission.request_id.clone(),
                option_id: "allow-once".into(),
            },
            None,
        ))
        .await
        .expect("first responder must be accepted");
    let second = fixture
        .coordinator
        .answer_permission(request(
            AnswerPermissionRequest {
                instance_id: "main".into(),
                generation_id: generation.clone(),
                request_id: permission.request_id,
                option_id: "reject".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(second.code(), Code::AlreadyExists);
    let queued = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-queued".into(),
                text: "queued draft".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(queued.message_id.starts_with("prompt-"));
    let cancel = fixture
        .coordinator
        .cancel_turn(request(
            CancelTurnRequest {
                instance_id: "main".into(),
                generation_id: generation.clone(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(cancel.code(), Code::FailedPrecondition);
    let stopped = fixture
        .coordinator
        .stop_turn(request(
            StopTurnRequest {
                instance_id: "main".into(),
                generation_id: generation,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(!stopped.returned_to_composer.is_empty() || stopped.cancelled_turn);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn list_history_paginates_newest_first() {
    let mut fixture = Fixture::start().await;
    persist_history(&fixture.runtime.work_db, "main", "gen:old", 1_000, "older");
    persist_history(&fixture.runtime.work_db, "main", "gen:new", 2_000, "newer");
    let page = fixture
        .coordinator
        .list_history(request(
            ListHistoryRequest {
                instance_id: "main".into(),
                page_size: 1,
                page_token: String::new(),
                product_id: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(page.entries.len(), 1);
    assert!(!page.next_page_token.is_empty());
    let next = fixture
        .coordinator
        .list_history(request(
            ListHistoryRequest {
                instance_id: "main".into(),
                page_size: 1,
                page_token: page.next_page_token,
                product_id: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(next.entries.len(), 1);
    assert_ne!(page.entries[0].session_id, next.entries[0].session_id);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn revoke_paired_device_tears_down_device_instance() {
    let mut fixture = Fixture::start().await;
    let paired = fixture.pair().await;
    let device_instance = format!("device:{}", paired.device_id);
    fixture.runtime.ensure_instance(&device_instance).await.unwrap();
    assert!(fixture.runtime.live(&device_instance).await.unwrap().is_some());
    fixture
        .session
        .revoke_paired_device(request(
            RevokePairedDeviceRequest {
                device_id: paired.device_id.clone(),
            },
            None,
        ))
        .await
        .unwrap();
    let stopped = fixture.runtime.stopped_instances().await;
    assert!(
        stopped.iter().any(|id| id == &device_instance),
        "expected teardown of {device_instance}, stopped={stopped:?}"
    );
    assert!(fixture.runtime.live(&device_instance).await.unwrap().is_none());
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn remote_device_cannot_use_another_device_instance() {
    let mut fixture = Fixture::start().await;
    let paired = fixture.pair().await;
    let error = fixture
        .remote_coordinator
        .ensure_instance(request(
            EnsureInstanceRequest {
                instance_id: "device:someone-else".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn watch_emits_message_and_tool_call_that_share_a_seq() {
    let mut fixture = Fixture::start().await;
    let mut watch = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let _ = next_frame(&mut watch).await;
    let _ = next_frame(&mut watch).await;
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);
    fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-tool".into(),
                text: "run a tool".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap();
    host.wait_for_prompt_count(1).await;
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": "msg-1",
                "content": {"type": "text", "text": "Working"}
            }
        }
    }));
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "touch x",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": "touch x"}
            }
        }
    }));
    let mut saw_tool = false;
    let mut saw_message = false;
    for _ in 0..12 {
        if let Some(conversation_frame::Body::Item(item)) = next_frame(&mut watch).await.body {
            match item.body {
                Some(chat_item::Body::Activity(activity)) if activity.kind == ActivityKind::ToolCall as i32 => {
                    saw_tool = true;
                }
                Some(chat_item::Body::Message(_)) => saw_message = true,
                _ => {}
            }
        }
        if saw_tool && saw_message {
            break;
        }
    }
    assert!(saw_message, "flushed in-progress message must be forwarded");
    assert!(saw_tool, "tool call that shares the journal seq must be forwarded");
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn watch_ends_unavailable_when_the_instance_is_recreated() {
    let mut fixture = Fixture::start().await;
    let listed = fixture
        .coordinator
        .list_instances(request(ListInstancesRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    let generation = listed.instances[0].generation_id.clone();
    let mut watch = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: None,
                view_revision: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let _ = next_frame(&mut watch).await;
    let _ = next_frame(&mut watch).await;
    fixture
        .coordinator
        .recreate_instance(request(
            RecreateInstanceRequest {
                instance_id: "main".into(),
                expected_generation_id: generation,
            },
            None,
        ))
        .await
        .unwrap();
    let status = wait_stream_status(&mut watch).await;
    assert_eq!(status.code(), Code::Unavailable);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn send_retry_after_recreate_returns_the_original_message_id() {
    let mut fixture = Fixture::start().await;
    let sent = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-retry".into(),
                text: "same payload".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(!sent.message_id.is_empty());
    let host = fixture.runtime.host("main").await;
    host.wait_for_prompt_count(1).await;
    let service = fixture.runtime.live("main").await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let items = service.fetch(0).await.unwrap().items;
            if items.iter().any(|item| item.id == sent.message_id) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let recreated = fixture
        .coordinator
        .recreate_instance(request(
            RecreateInstanceRequest {
                instance_id: "main".into(),
                expected_generation_id: sent.generation_id.clone(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_ne!(recreated.generation_id, sent.generation_id);
    let retry = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-retry".into(),
                text: "same payload".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retry.message_id, sent.message_id);
    assert_eq!(retry.generation_id, sent.generation_id);
    let conflict = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-retry".into(),
                text: "different payload".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), Code::AlreadyExists);
    fixture.runtime.send_idempotency.store(false, Ordering::SeqCst);
    let flag_off = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-retry".into(),
                text: "same payload".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(flag_off.generation_id, recreated.generation_id);
    assert_ne!(flag_off.message_id, sent.message_id);
    fixture.runtime.host("main").await.wait_for_prompt_count(1).await;
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn get_chat_image_reads_a_previous_generation_after_recreate() {
    let mut fixture = Fixture::start().await;
    let png = tiny_png();
    let uploaded = fixture
        .coordinator
        .upload_chat_image(request(
            UploadChatImageRequest {
                instance_id: "main".into(),
                client_upload_id: "chip-old".into(),
                image: Some(InlineChatImage {
                    data: png.clone(),
                    mime_type: "image/png".into(),
                    filename: Some("shot.png".into()),
                }),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let sent = fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-old-img".into(),
                text: String::new(),
                images: vec![ChatImageInput {
                    source: Some(chat_image_input::Source::UploadedImageId(uploaded.image_id.clone())),
                }],
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    fixture
        .coordinator
        .recreate_instance(request(
            RecreateInstanceRequest {
                instance_id: "main".into(),
                expected_generation_id: sent.generation_id.clone(),
            },
            None,
        ))
        .await
        .unwrap();
    let mut stream = fixture
        .coordinator
        .get_chat_image(request(
            GetChatImageRequest {
                instance_id: "main".into(),
                generation_id: sent.generation_id,
                image_id: uploaded.image_id,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        bytes.extend_from_slice(&chunk.data);
        if chunk.eof {
            break;
        }
    }
    assert_eq!(bytes, png);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn generation_bound_rpcs_do_not_spawn_a_stopped_session() {
    let mut fixture = Fixture::start().await;
    let listed = fixture
        .coordinator
        .list_instances(request(ListInstancesRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    let generation = listed.instances[0].generation_id.clone();
    fixture.runtime.stop_instance("main").await.unwrap();
    let error = fixture
        .coordinator
        .answer_permission(request(
            AnswerPermissionRequest {
                instance_id: "main".into(),
                generation_id: generation,
                request_id: "0".into(),
                option_id: "allow-once".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(fixture.runtime.live("main").await.unwrap().is_none());
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn remote_instances_flag_off_routes_device_chat_to_main() {
    let mut fixture = Fixture::start().await;
    fixture.runtime.remote_instances.store(false, Ordering::SeqCst);
    let paired = fixture.pair().await;
    let listed = fixture
        .remote_coordinator
        .list_instances(request(ListInstancesRequest {}, Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.instances.len(), 1);
    assert_eq!(listed.instances[0].instance_id, "main");
    let ensured = fixture
        .remote_coordinator
        .ensure_instance(request(
            EnsureInstanceRequest {
                instance_id: format!("device:{}", paired.device_id),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ensured.instance_id, "main");
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn queued_send_can_be_resent_after_recreate() {
    let mut fixture = Fixture::start().await;
    fixture.runtime.live_or_ensure("main").await.unwrap();
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);
    let send = |id: &str| {
        request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: id.into(),
                text: id.into(),
                images: vec![],
            },
            None,
        )
    };
    let first = fixture
        .coordinator
        .send_message(send("running"))
        .await
        .unwrap()
        .into_inner();
    let host = fixture.runtime.host("main").await;
    host.wait_for_prompt_count(1).await;
    let queued = fixture
        .coordinator
        .send_message(send("queued"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(host.sent_prompts().len(), 1);
    fixture
        .coordinator
        .recreate_instance(request(
            RecreateInstanceRequest {
                instance_id: "main".into(),
                expected_generation_id: first.generation_id,
            },
            None,
        ))
        .await
        .unwrap();
    let resent = fixture
        .coordinator
        .send_message(send("queued"))
        .await
        .unwrap()
        .into_inner();
    assert_ne!(resent.generation_id, queued.generation_id);
    assert_ne!(resent.message_id, queued.message_id);
    let new_host = fixture.runtime.host("main").await;
    new_host.wait_for_prompt_count(1).await;
    let retry = fixture
        .coordinator
        .send_message(send("queued"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retry.message_id, resent.message_id);
    assert_eq!(new_host.sent_prompts().len(), 1);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn remote_list_history_without_instance_id_excludes_other_devices() {
    let mut fixture = Fixture::start().await;
    let paired = fixture.pair().await;
    let own = format!("device:{}", paired.device_id);
    persist_history(&fixture.runtime.work_db, "main", "gen:main", 1_000, "main turn");
    persist_history(&fixture.runtime.work_db, &own, "gen:own", 2_000, "own turn");
    persist_history(
        &fixture.runtime.work_db,
        "device:other-1",
        "gen:other",
        3_000,
        "other turn",
    );
    let page = fixture
        .remote_coordinator
        .list_history(request(
            ListHistoryRequest {
                instance_id: String::new(),
                page_size: 10,
                page_token: String::new(),
                product_id: None,
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let instances: Vec<_> = page.entries.iter().map(|entry| entry.instance_id.as_str()).collect();
    assert!(
        instances.contains(&"main"),
        "unified history must include main: {instances:?}"
    );
    assert!(
        instances.contains(&own.as_str()),
        "unified history must include the caller's device: {instances:?}"
    );
    assert!(
        !instances.contains(&"device:other-1"),
        "a paired device must not read another device's history: {instances:?}"
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn replay_resume_after_any_item_frame_is_lossless() {
    let mut fixture = Fixture::start().await;
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);
    fixture
        .coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-replay".into(),
                text: "run a tool".into(),
                images: vec![],
            },
            None,
        ))
        .await
        .unwrap();
    host.wait_for_prompt_count(1).await;
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "touch x",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": "touch x"}
            }
        }
    }));
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-2",
                "title": "touch y",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": "touch y"}
            }
        }
    }));
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "title": "touch x",
                "kind": "execute",
                "status": "completed",
                "rawInput": {"command": "touch x"}
            }
        }
    }));
    let service = fixture.runtime.live("main").await.unwrap().unwrap();
    let generation = service.generation_id().to_owned();
    // Wait for the tool call to complete: that moves its updated_seq past the
    // call created after it, so item order and update order disagree.
    let expected = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let items = service.fetch(0).await.unwrap().items;
            let tool = items.iter().find(|item| {
                matches!(&item.kind, CoordinatorChatItemKind::ToolCall(call)
                    if call.status == CoordinatorChatToolStatus::Completed)
            });
            if let Some(tool) = tool
                && items
                    .iter()
                    .any(|item| item.seq > tool.seq && item.updated_seq < tool.updated_seq)
            {
                break items.into_iter().map(|item| item.id).collect::<Vec<_>>();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the completed tool call must be updated after a later item");
    let watch = |seq: u64| {
        let mut coordinator = fixture.coordinator.clone();
        let cursor = Cursor {
            epoch_id: generation.clone(),
            seq,
        };
        async move {
            coordinator
                .watch_conversation(request(
                    WatchConversationRequest {
                        instance_id: "main".into(),
                        resume_cursor: Some(cursor),
                        view_revision: 0,
                    },
                    None,
                ))
                .await
                .unwrap()
                .into_inner()
        }
    };
    let mut replay = watch(1).await;
    let mut delivered = Vec::new();
    loop {
        let frame = next_frame(&mut replay).await;
        match frame.body {
            Some(conversation_frame::Body::Item(item)) => {
                delivered.push((item.id, frame.cursor.expect("replay frames carry a cursor").seq));
            }
            Some(conversation_frame::Body::CaughtUp(_)) => break,
            _ => {}
        }
    }
    drop(replay);
    // Disconnect after each item frame in turn and resume from its cursor.
    for cut in 1..=delivered.len() {
        let mut resumed = watch(delivered[cut - 1].1).await;
        let mut seen: Vec<_> = delivered[..cut].iter().map(|(id, _)| id.clone()).collect();
        loop {
            match next_frame(&mut resumed).await.body {
                Some(conversation_frame::Body::Item(item)) => seen.push(item.id),
                Some(conversation_frame::Body::CaughtUp(_)) => break,
                _ => {}
            }
        }
        for id in &expected {
            assert!(
                seen.contains(id),
                "resuming after item frame {cut} must still deliver {id}, got {seen:?}"
            );
        }
    }
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn send_rejects_another_device_upload_id() {
    let mut fixture = Fixture::start().await;
    let owner = fixture.pair().await;
    let other = fixture.pair().await;
    let png = tiny_png();
    let uploaded = fixture
        .remote_coordinator
        .upload_chat_image(request(
            UploadChatImageRequest {
                instance_id: "main".into(),
                client_upload_id: "chip-secret".into(),
                image: Some(InlineChatImage {
                    data: png,
                    mime_type: "image/png".into(),
                    filename: Some("shot.png".into()),
                }),
            },
            Some(&owner.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(uploaded.image_id.starts_with("upload-"));
    let denied = fixture
        .remote_coordinator
        .send_message(request(
            SendMessageRequest {
                instance_id: "main".into(),
                client_message_id: "cm-stolen".into(),
                text: String::new(),
                images: vec![ChatImageInput {
                    source: Some(chat_image_input::Source::UploadedImageId(uploaded.image_id)),
                }],
            },
            Some(&other.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    fixture.server.shutdown().await;
}

async fn open_watch(
    fixture: &mut Fixture,
    resume_cursor: Option<Cursor>,
    view_revision: u64,
) -> tonic::Streaming<ConversationFrame> {
    let watch = WatchConversationRequest {
        instance_id: "main".into(),
        resume_cursor,
        view_revision,
    };
    fixture
        .coordinator
        .watch_conversation(request(watch, None))
        .await
        .unwrap()
        .into_inner()
}

async fn next_snapshot(stream: &mut tonic::Streaming<ConversationFrame>) -> ConversationSnapshot {
    loop {
        if let Some(conversation_frame::Body::Snapshot(snapshot)) = next_frame(stream).await.body {
            return snapshot;
        }
    }
}

async fn set_cleared(fixture: &mut Fixture, cleared: bool) -> SetConversationClearedResponse {
    let input = SetConversationClearedRequest {
        instance_id: "main".into(),
        cleared,
    };
    fixture
        .coordinator
        .set_conversation_cleared(request(input, None))
        .await
        .unwrap()
        .into_inner()
}

async fn send(fixture: &mut Fixture, client_message_id: &str, text: &str) -> SendMessageResponse {
    let input = SendMessageRequest {
        instance_id: "main".into(),
        client_message_id: client_message_id.into(),
        text: text.into(),
        images: vec![],
    };
    fixture
        .coordinator
        .send_message(request(input, None))
        .await
        .unwrap()
        .into_inner()
}

async fn history_entries(fixture: &mut Fixture) -> usize {
    let input = ListHistoryRequest {
        instance_id: "main".into(),
        page_size: 10,
        page_token: String::new(),
        product_id: None,
    };
    fixture
        .coordinator
        .list_history(request(input, None))
        .await
        .unwrap()
        .into_inner()
        .entries
        .len()
}

#[tokio::test]
async fn clearing_keeps_watchers_in_step_across_reconnect_and_undo_restores_history() {
    let mut fixture = Fixture::start().await;
    persist_history(&fixture.runtime.work_db, "main", "gen:old", 1_000, "older");
    fixture.runtime.host("main").await.set_auto_reply(false);
    let mut first = open_watch(&mut fixture, None, 0).await;
    let mut second = open_watch(&mut fixture, None, 0).await;
    let sent = send(&mut fixture, "cm-before", "before the clear").await;
    wait_item(&mut first).await;
    wait_item(&mut second).await;
    assert_eq!(history_entries(&mut fixture).await, 1);

    let cleared = set_cleared(&mut fixture, true).await;
    assert!(cleared.cleared);
    for watch in [&mut first, &mut second] {
        let snapshot = next_snapshot(watch).await;
        assert!(snapshot.items.is_empty());
        let state = snapshot.state.unwrap();
        assert!(state.cleared);
        assert_eq!(state.view_revision, cleared.view_revision);
    }
    assert_eq!(history_entries(&mut fixture).await, 0);

    // A client that last saw the uncleared view is reset rather than replayed.
    let cursor = Some(Cursor {
        epoch_id: sent.generation_id.clone(),
        seq: 0,
    });
    let mut stale = open_watch(&mut fixture, cursor.clone(), 0).await;
    let reset = next_snapshot(&mut stale).await;
    assert_eq!(reset.reset_reason, ResetReason::CursorExpired as i32);
    assert!(reset.items.is_empty());
    let mut current = open_watch(&mut fixture, cursor, cleared.view_revision).await;
    loop {
        match next_frame(&mut current).await.body {
            Some(conversation_frame::Body::CaughtUp(_)) => break,
            Some(conversation_frame::Body::Item(item)) => panic!("cleared item replayed: {}", item.id),
            _ => {}
        }
    }

    let restored = set_cleared(&mut fixture, false).await;
    assert!(!restored.cleared);
    assert!(restored.view_revision > cleared.view_revision);
    for watch in [&mut first, &mut second] {
        let snapshot = next_snapshot(watch).await;
        assert!(snapshot.items.iter().any(|item| item.id == sent.message_id));
    }
    assert_eq!(history_entries(&mut fixture).await, 1);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn a_pending_permission_request_survives_a_clear() {
    let mut fixture = Fixture::start().await;
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);
    let mut watch = open_watch(&mut fixture, None, 0).await;
    send(&mut fixture, "cm-perm", "need permission").await;
    host.wait_for_prompt_count(1).await;
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "session/request_permission",
        "params": {
            "sessionId": "sess-1",
            "toolCall": {
                "toolCallId": "toolu_1",
                "title": "touch x",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": "touch x"}
            },
            "options": [{"optionId": "allow-once", "name": "Yes", "kind": "allow_once"}]
        }
    }));
    let permission = wait_permission(&mut watch).await;

    set_cleared(&mut fixture, true).await;
    let snapshot = next_snapshot(&mut watch).await;
    let shown = snapshot
        .items
        .into_iter()
        .filter_map(|item| match item.body {
            Some(chat_item::Body::Permission(permission)) => Some(permission.request_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(shown, vec![permission.request_id]);
    fixture.server.shutdown().await;
}

async fn wait_state_counts(stream: &mut tonic::Streaming<ConversationFrame>) -> (Option<u32>, Option<u32>, Cursor) {
    loop {
        let frame = next_frame(stream).await;
        if let Some(conversation_frame::Body::State(state)) = frame.body {
            let roster = state.agent_roster.as_ref().expect("independent agent roster");
            let listed_running = roster
                .items
                .iter()
                .filter(|item| {
                    matches!(&item.body,
                Some(chat_item::Body::Activity(activity)) if activity.status == "running")
                })
                .count();
            assert_eq!(
                listed_running + roster.omitted_running_count as usize,
                (state.running_background_agent_count.unwrap_or(0) + state.running_unknown_agent_count.unwrap_or(0))
                    as usize
            );
            return (
                state.running_background_agent_count,
                state.running_unknown_agent_count,
                frame.cursor.expect("cursor on live state frame"),
            );
        }
    }
}

fn roster_item_ids(state: &ConversationState) -> Vec<String> {
    state
        .agent_roster
        .as_ref()
        .map(|roster| roster.items.iter().map(|item| item.id.clone()).collect())
        .unwrap_or_default()
}

fn spawn_background_agent(session_id: &str, name: &str) -> serde_json::Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": session_id,
                "name": name,
                "task": name,
                "launchMode": "background",
                "capabilities": {}
            }
        }
    })
}

async fn wait_replay_state(stream: &mut tonic::Streaming<ConversationFrame>) -> ConversationState {
    let mut state = None;
    loop {
        match next_frame(stream).await.body {
            Some(conversation_frame::Body::State(next)) => state = Some(next),
            Some(conversation_frame::Body::CaughtUp(_)) => {
                return state.expect("resume replay includes a state frame");
            }
            Some(
                conversation_frame::Body::Item(_)
                | conversation_frame::Body::InProgress(_)
                | conversation_frame::Body::Delta(_),
            ) => {}
            other => panic!("unexpected resume frame: {other:?}"),
        }
    }
}

#[tokio::test]
async fn subagent_fields_and_running_counts_flow_across_live_resume_and_clear() {
    let mut fixture = Fixture::start().await;
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);

    let mut watch = open_watch(&mut fixture, None, 0).await;
    let initial = next_snapshot(&mut watch).await;
    let initial_state = initial.state.unwrap();
    assert_eq!(initial_state.running_background_agent_count, Some(0));
    assert_eq!(initial_state.running_unknown_agent_count, Some(0));

    // Spawn an agent without nativeSubagentLaunchMode capability: counts as unknown.
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": "child-1",
                "name": "CI watcher",
                "task": "Watch checks",
                "launchMode": "background",
                "capabilities": {}
            }
        }
    }));
    let agent_item = wait_item(&mut watch).await;
    let Some(chat_item::Body::Activity(agent_activity)) = agent_item.body else {
        panic!("expected agent activity");
    };
    assert_eq!(agent_activity.kind, ActivityKind::Agent as i32);
    assert_eq!(agent_activity.session_id.as_deref(), Some("child-1"));
    assert_eq!(agent_activity.launch_mode, Some(AgentLaunchMode::Unknown as i32));
    let (bg, unk, cursor_after_spawn) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(0), Some(1)));

    // Child tool call arrives with agent_session_id pointing to child-1.
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "child-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tool-child-1",
                "name": "Bash",
                "title": "bazel test",
                "status": "in_progress",
                "kind": "execute"
            }
        }
    }));
    let tool_item = wait_item(&mut watch).await;
    let Some(chat_item::Body::Activity(tool_activity)) = tool_item.body else {
        panic!("expected tool activity");
    };
    assert_eq!(tool_activity.agent_session_id.as_deref(), Some("child-1"));
    assert_eq!(tool_activity.tool_call_id.as_deref(), Some("tool-child-1"));

    // ListInstances reflects the live count.
    let instances = fixture
        .coordinator
        .list_instances(request(ListInstancesRequest {}, None))
        .await
        .unwrap()
        .into_inner()
        .instances;
    let main_state = instances
        .iter()
        .find(|i| i.instance_id == "main")
        .unwrap()
        .state
        .as_ref()
        .unwrap();
    assert_eq!(main_state.running_background_agent_count, Some(0));
    assert_eq!(main_state.running_unknown_agent_count, Some(1));

    // Reconnect/resume after the agent started still receives the live count.
    let mut resumed = open_watch(&mut fixture, Some(cursor_after_spawn.clone()), 0).await;
    let (rbg, runk, _) = wait_state_counts(&mut resumed).await;
    assert_eq!((rbg, runk), (Some(0), Some(1)));

    // Clear while the agent is running; counts and roster survive reconnect.
    let cleared = set_cleared(&mut fixture, true).await;
    let cleared_snapshot = next_snapshot(&mut watch).await;
    let cleared_state = cleared_snapshot.state.unwrap();
    assert_eq!(cleared_state.running_unknown_agent_count, Some(1));
    assert_eq!(cleared_state.agent_roster.unwrap().items[0].id, agent_item.id);
    let mut cleared_resume = open_watch(&mut fixture, Some(cursor_after_spawn), cleared.view_revision).await;
    let (bg, unk, _) = wait_state_counts(&mut cleared_resume).await;
    assert_eq!((bg, unk), (Some(0), Some(1)));
    // Restore to retain the remainder of this live lifecycle test's view assumptions.
    set_cleared(&mut fixture, false).await;
    next_snapshot(&mut watch).await;

    // Completing the agent drops the count to 0 and sends ended_ts_ms.
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "subagent_state_update",
                "subagentSessionId": "child-1",
                "state": "completed"
            }
        }
    }));
    // The earlier tool call also re-emits the agent item with updated latest_activity.
    let finished_activity = loop {
        let item = wait_item(&mut watch).await;
        if let Some(chat_item::Body::Activity(activity)) = item.body
            && activity.kind == ActivityKind::Agent as i32
            && activity.status == "completed"
        {
            break activity;
        }
    };
    assert!(finished_activity.ended_ts_ms.is_some());
    let (bg, unk, _) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(0), Some(0)));

    // Clearing hides old items, and a new running agent count still updates live.
    let cleared = set_cleared(&mut fixture, true).await;
    let cleared_snap = next_snapshot(&mut watch).await;
    let cleared_state = cleared_snap.state.unwrap();
    assert!(cleared_state.cleared);
    assert_eq!(cleared_state.view_revision, cleared.view_revision);
    assert_eq!(cleared_state.running_background_agent_count, Some(0));
    assert_eq!(cleared_state.running_unknown_agent_count, Some(0));
    assert!(cleared_state.agent_roster.as_ref().unwrap().items.is_empty());

    // A previously finished agent can resume after Clear chat while its original
    // item stays hidden. The independent roster must still explain the count.
    host.emit_from_agent(json!({
        "jsonrpc": "2.0", "method": "session/update",
        "params": { "sessionId": "sess-1", "update": {
            "sessionUpdate": "subagent_state_update", "subagentSessionId": "child-1", "state": "running"
        }}
    }));
    loop {
        match next_frame(&mut watch).await.body {
            Some(conversation_frame::Body::Item(item)) => assert_ne!(item.id, agent_item.id),
            Some(conversation_frame::Body::State(state)) => {
                assert_eq!(state.running_unknown_agent_count, Some(1));
                assert_eq!(state.agent_roster.unwrap().items[0].id, agent_item.id);
                break;
            }
            _ => {}
        }
    }
    host.emit_from_agent(json!({
        "jsonrpc": "2.0", "method": "session/update",
        "params": { "sessionId": "sess-1", "update": {
            "sessionUpdate": "subagent_state_update", "subagentSessionId": "child-1", "state": "completed"
        }}
    }));
    let (bg, unk, _) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(0), Some(0)));

    // Spawn a second agent and fail it; counts go 0 -> 1 -> 0 even after clear.
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": "child-2",
                "name": "Audit",
                "task": "Audit deps",
                "capabilities": {}
            }
        }
    }));
    let (bg, unk, _) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(0), Some(1)));
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "subagent_state_update",
                "subagentSessionId": "child-2",
                "state": "failed"
            }
        }
    }));
    let (bg, unk, _) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(0), Some(0)));

    fixture.server.shutdown().await;
}

#[tokio::test]
async fn resume_keeps_a_finished_background_agent_until_clear_hides_it() {
    let mut fixture = Fixture::start().await;
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);
    host.announce_native_subagent_launch_mode();

    let mut watch = open_watch(&mut fixture, None, 0).await;
    next_snapshot(&mut watch).await;

    host.emit_from_agent(spawn_background_agent("child-done", "CI watcher"));
    let agent_item = wait_item(&mut watch).await;
    let Some(chat_item::Body::Activity(spawned)) = &agent_item.body else {
        panic!("expected agent activity");
    };
    assert_eq!(spawned.launch_mode, Some(AgentLaunchMode::Background as i32));
    let (bg, unk, _) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(1), Some(0)));

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    host.emit_wire_at(
        Direction::FromAgent,
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "subagent_state_update",
                    "subagentSessionId": "child-done",
                    "state": "completed"
                }
            }
        }),
        Some(now_ms),
    );
    loop {
        let item = wait_item(&mut watch).await;
        if let Some(chat_item::Body::Activity(activity)) = &item.body
            && activity.kind == ActivityKind::Agent as i32
            && activity.status == "completed"
        {
            break;
        }
    }
    let (bg, unk, _) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(0), Some(0)));

    // Advance the cursor past the agent's last update so resume fetch is a
    // delta that does not include that finished agent.
    let sent = send(&mut fixture, "cm-after-finish", "later").await;
    let later = loop {
        let item = wait_item(&mut watch).await;
        if item.id == sent.message_id {
            break item;
        }
    };
    let cursor = Cursor {
        epoch_id: sent.generation_id.clone(),
        seq: later.updated_seq,
    };

    let mut resumed = open_watch(&mut fixture, Some(cursor.clone()), 0).await;
    let replayed = wait_replay_state(&mut resumed).await;
    assert!(
        roster_item_ids(&replayed).contains(&agent_item.id),
        "finished background agent must stay in the roster across resume"
    );

    let cleared = set_cleared(&mut fixture, true).await;
    let mut cleared_resume = open_watch(&mut fixture, Some(cursor), cleared.view_revision).await;
    let hidden = wait_replay_state(&mut cleared_resume).await;
    assert!(
        !roster_item_ids(&hidden).contains(&agent_item.id),
        "Clear chat must hide the finished agent from the resume roster"
    );
    assert_eq!(hidden.running_background_agent_count, Some(0));

    fixture.server.shutdown().await;
}

#[tokio::test]
async fn activity_only_tool_event_flushes_roster_state_without_count_or_status_change() {
    let mut fixture = Fixture::start().await;
    let host = fixture.runtime.host("main").await;
    host.set_auto_reply(false);

    let mut watch = open_watch(&mut fixture, None, 0).await;
    next_snapshot(&mut watch).await;

    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "subagent_spawned",
                "subagentSessionId": "child-activity",
                "name": "CI watcher",
                "task": "Watch checks",
                "launchMode": "background",
                "capabilities": {}
            }
        }
    }));
    let agent_item = wait_item(&mut watch).await;
    let (bg, unk, _) = wait_state_counts(&mut watch).await;
    assert_eq!((bg, unk), (Some(0), Some(1)));

    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "child-activity",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tool-activity-1",
                "name": "Bash",
                "title": "bazel test",
                "status": "in_progress",
                "kind": "execute"
            }
        }
    }));

    let state = loop {
        let frame = next_frame(&mut watch).await;
        match frame.body {
            Some(conversation_frame::Body::State(state)) => break state,
            Some(
                conversation_frame::Body::Item(_)
                | conversation_frame::Body::CaughtUp(_)
                | conversation_frame::Body::InProgress(_)
                | conversation_frame::Body::Delta(_),
            ) => {}
            other => panic!("unexpected frame while waiting for activity roster flush: {other:?}"),
        }
    };
    assert_eq!(state.running_background_agent_count, bg);
    assert_eq!(state.running_unknown_agent_count, unk);
    let roster = state.agent_roster.expect("independent agent roster");
    let listed = roster
        .items
        .iter()
        .find(|item| item.id == agent_item.id)
        .expect("running agent stays listed");
    let Some(chat_item::Body::Activity(activity)) = &listed.body else {
        panic!("expected agent activity");
    };
    assert_eq!(activity.status, "running");
    assert_eq!(activity.text, "bazel test · running");

    fixture.server.shutdown().await;
}
