use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::coordinator_service::InstanceSnapshot;
use boss_client_grpc::session_service::now_epoch_s;
use boss_client_grpc::{
    ClientServer, ClientServerStart, CoordinatorRuntime, EngineHealth, EngineStatus, RunningServer,
};
use boss_engine_coordinator_chat::{
    ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning, read_stored,
};
use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol::{
    CoordinatorChatHistoryPage, CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem,
    CoordinatorChatMessageRole, CoordinatorChatToolStatus,
};
use boss_protocol_client::v1::{
    coordinator_service_client::CoordinatorServiceClient, session_service_client::SessionServiceClient, *,
};
use boss_work_db::{
    COORDINATOR_HISTORY_SOURCE_CHAT_GENERATION, CoordinatorHistoryCursor, CoordinatorHistoryItemInput,
    CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput, PRODUCT_SOURCE_UNSCOPED, WorkDb,
};
use futures::StreamExt;
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tonic::{
    Code, Request, Status,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};

struct LiveChat {
    service: ChatService,
    _host: Arc<MockHost>,
}

struct InstanceHome {
    dir: tempfile::TempDir,
    live: Option<LiveChat>,
}

struct TestRuntime {
    instances: Mutex<HashMap<String, InstanceHome>>,
    stopped: Mutex<Vec<String>>,
    work_db: WorkDb,
    remote_instances: AtomicBool,
    send_idempotency: Arc<AtomicBool>,
}

impl TestRuntime {
    fn new(work_db: WorkDb) -> Arc<Self> {
        Arc::new(Self {
            instances: Mutex::new(HashMap::new()),
            stopped: Mutex::new(Vec::new()),
            work_db,
            remote_instances: AtomicBool::new(true),
            send_idempotency: Arc::new(AtomicBool::new(true)),
        })
    }

    async fn host(&self, instance_id: &str) -> Arc<MockHost> {
        self.instances
            .lock()
            .await
            .get(instance_id)
            .and_then(|home| home.live.as_ref())
            .map(|live| live._host.clone())
            .expect("live host")
    }

    async fn snapshot(instance_id: &str, service: &ChatService) -> InstanceSnapshot {
        let state = service
            .fetch(u64::MAX)
            .await
            .map(|fetch| fetch.state)
            .unwrap_or_default();
        InstanceSnapshot {
            instance_id: instance_id.to_owned(),
            generation_id: service.generation_id().to_owned(),
            display_name: instance_id.to_owned(),
            state,
        }
    }
}

#[async_trait::async_trait]
impl CoordinatorRuntime for TestRuntime {
    fn remote_instances_enabled(&self) -> bool {
        self.remote_instances.load(Ordering::SeqCst)
    }

    fn route_remote_instance(&self, requested: &str) -> String {
        if self.remote_instances_enabled() || requested == "main" {
            requested.to_owned()
        } else {
            "main".to_owned()
        }
    }

    async fn read_generation_image(
        &self,
        instance_id: &str,
        generation_id: &str,
        image_id: &str,
    ) -> Result<(Vec<u8>, boss_engine_coordinator_chat::PromptImageRef), Box<Status>> {
        let root = self
            .instances
            .lock()
            .await
            .get(instance_id)
            .map(|home| home.dir.path().join("chat"))
            .ok_or_else(|| Status::not_found("coordinator instance store is not configured"))?;
        let generation_id = generation_id.to_owned();
        let image_id = image_id.to_owned();
        let stored = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let store = GenerationStore::new(root);
            let generation = store
                .open(&generation_id)
                .map_err(|_| format!("generation {generation_id} is not stored"))?;
            read_stored(&generation, &image_id).map_err(|_| "chat image is not stored in this generation".to_owned())
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?;
        stored.map_err(|reason| Box::new(Status::not_found(reason)))
    }

    async fn list_instances(&self) -> Result<Vec<InstanceSnapshot>, Box<Status>> {
        let instances = self.instances.lock().await;
        let mut snapshots = Vec::new();
        for (id, home) in instances.iter() {
            if let Some(live) = &home.live {
                snapshots.push(Self::snapshot(id, &live.service).await);
            }
        }
        Ok(snapshots)
    }

    async fn ensure_instance(&self, instance_id: &str) -> Result<InstanceSnapshot, Box<Status>> {
        let mut instances = self.instances.lock().await;
        let home = instances.entry(instance_id.to_owned()).or_insert_with(|| InstanceHome {
            dir: tempfile::tempdir().unwrap(),
            live: None,
        });
        if home.live.is_none() {
            home.live = Some(spawn_chat_in(home.dir.path(), self.send_idempotency.clone()).await);
        }
        let live = home.live.as_ref().unwrap();
        Ok(Self::snapshot(instance_id, &live.service).await)
    }

    async fn live_or_ensure(&self, instance_id: &str) -> Result<ChatService, Box<Status>> {
        self.ensure_instance(instance_id).await?;
        self.live(instance_id)
            .await?
            .ok_or_else(|| Status::failed_precondition("the chat backend is not running").into())
    }

    async fn live(&self, instance_id: &str) -> Result<Option<ChatService>, Box<Status>> {
        Ok(self
            .instances
            .lock()
            .await
            .get(instance_id)
            .and_then(|home| home.live.as_ref().map(|live| live.service.clone())))
    }

    async fn recreate(&self, instance_id: &str, expected_generation_id: &str) -> Result<InstanceSnapshot, Box<Status>> {
        let mut instances = self.instances.lock().await;
        let home = instances
            .get_mut(instance_id)
            .ok_or_else(|| Status::failed_precondition("expected_generation_id does not match the live instance"))?;
        let current = home
            .live
            .as_ref()
            .map(|live| live.service.generation_id().to_owned())
            .unwrap_or_default();
        if current != expected_generation_id {
            return Err(Status::failed_precondition("expected_generation_id does not match the live instance").into());
        }
        if let Some(live) = home.live.take() {
            live.service.shutdown().await;
        }
        home.live = Some(spawn_chat_in(home.dir.path(), self.send_idempotency.clone()).await);
        let live = home.live.as_ref().unwrap();
        Ok(Self::snapshot(instance_id, &live.service).await)
    }

    async fn stop_instance(&self, instance_id: &str) -> Result<(), Box<Status>> {
        if let Some(home) = self.instances.lock().await.get_mut(instance_id)
            && let Some(live) = home.live.take()
        {
            live.service.shutdown().await;
        }
        self.stopped.lock().await.push(instance_id.to_owned());
        Ok(())
    }

    async fn list_history(
        &self,
        instance_ids: Option<&[String]>,
        product_id: Option<&str>,
        page_size: u32,
        before: Option<&CoordinatorHistoryCursor>,
    ) -> Result<CoordinatorChatHistoryPage, Box<Status>> {
        let db = self.work_db.clone();
        let instances = instance_ids.map(|ids| ids.to_vec());
        let product = product_id.map(str::to_owned);
        let cursor = before.cloned();
        tokio::task::spawn_blocking(move || {
            db.fetch_coordinator_instance_history_page(
                cursor.as_ref(),
                product.as_deref(),
                None,
                instances.as_deref(),
                page_size,
            )
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| Status::internal(error.to_string()).into())
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _directory: tempfile::TempDir,
    runtime: Arc<TestRuntime>,
    store: ClientAuthStore,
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
                .flags(flags)
                .classify(Arc::new(|_| LocalPeerClass::Operator))
                .status(receiver)
                .coordinator(runtime.clone())
                .build(),
        )
        .await
        .unwrap();
        let path = server.local_path.clone();
        let local = Endpoint::from_static("http://localhost")
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
            }))
            .await
            .unwrap();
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

async fn spawn_chat_in(store_root: &Path, send_idempotency: Arc<AtomicBool>) -> LiveChat {
    std::fs::set_permissions(store_root, std::fs::Permissions::from_mode(0o700)).ok();
    let generation = GenerationStore::new(store_root.join("chat")).create().unwrap();
    let host = Arc::new(MockHost::start(
        generation.dir(),
        generation.wire_path(),
        session_established_records("sess-1"),
        true,
    ));
    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: host.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        },
        redactor: CredentialRedactor::none(),
        tuning: ServiceTuning {
            strict_send_idempotency: boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
                send_idempotency.load(Ordering::SeqCst)
            }),
            ..ServiceTuning::default()
        },
    })
    .await
    .unwrap();
    wait_live(&service).await;
    LiveChat { service, _host: host }
}

async fn wait_live(service: &ChatService) {
    let mut status = service.status();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                *status.borrow_and_update(),
                boss_engine_coordinator_chat::ConnectionStatus::Live
            ) {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("chat service must reach Live");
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
async fn watch_send_and_concurrent_subscribers() {
    let mut fixture = Fixture::start().await;
    let mut first = fixture
        .coordinator
        .watch_conversation(request(
            WatchConversationRequest {
                instance_id: "main".into(),
                resume_cursor: None,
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
    let stopped = fixture.runtime.stopped.lock().await.clone();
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
