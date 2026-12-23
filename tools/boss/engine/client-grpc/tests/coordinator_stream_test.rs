use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::coordinator_service::InstanceSnapshot;
use boss_client_grpc::session_service::now_epoch_s;
use boss_client_grpc::{ClientServer, CoordinatorRuntime, EngineHealth, EngineStatus, RunningServer};
use boss_engine_coordinator_chat::{
    ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
};
use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol::{
    CoordinatorChatHistoryPage, CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem,
    CoordinatorChatMessageRole,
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
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tonic::{
    Code, Request, Status,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};

struct LiveChat {
    service: ChatService,
    _host: Arc<MockHost>,
    _dir: tempfile::TempDir,
}

struct TestRuntime {
    instances: Mutex<HashMap<String, LiveChat>>,
    stopped: Mutex<Vec<String>>,
    work_db: WorkDb,
}

impl TestRuntime {
    fn new(work_db: WorkDb) -> Arc<Self> {
        Arc::new(Self {
            instances: Mutex::new(HashMap::new()),
            stopped: Mutex::new(Vec::new()),
            work_db,
        })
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
    async fn list_instances(&self) -> Result<Vec<InstanceSnapshot>, Box<Status>> {
        let instances = self.instances.lock().await;
        let mut snapshots = Vec::new();
        for (id, live) in instances.iter() {
            snapshots.push(Self::snapshot(id, &live.service).await);
        }
        Ok(snapshots)
    }

    async fn ensure_instance(&self, instance_id: &str) -> Result<InstanceSnapshot, Box<Status>> {
        if let Some(live) = self.instances.lock().await.get(instance_id) {
            return Ok(Self::snapshot(instance_id, &live.service).await);
        }
        let live = spawn_chat().await;
        let snapshot = Self::snapshot(instance_id, &live.service).await;
        self.instances.lock().await.insert(instance_id.to_owned(), live);
        Ok(snapshot)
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
            .map(|live| live.service.clone()))
    }

    async fn recreate(&self, instance_id: &str, expected_generation_id: &str) -> Result<InstanceSnapshot, Box<Status>> {
        let mut instances = self.instances.lock().await;
        let current = instances
            .get(instance_id)
            .map(|live| live.service.generation_id().to_owned())
            .unwrap_or_default();
        if current != expected_generation_id {
            return Err(Status::failed_precondition("expected_generation_id does not match the live instance").into());
        }
        if let Some(live) = instances.remove(instance_id) {
            live.service.shutdown().await;
        }
        let live = spawn_chat().await;
        let snapshot = Self::snapshot(instance_id, &live.service).await;
        instances.insert(instance_id.to_owned(), live);
        Ok(snapshot)
    }

    async fn stop_instance(&self, instance_id: &str) -> Result<(), Box<Status>> {
        if let Some(live) = self.instances.lock().await.remove(instance_id) {
            live.service.shutdown().await;
        }
        self.stopped.lock().await.push(instance_id.to_owned());
        Ok(())
    }

    async fn list_history(
        &self,
        instance_id: Option<&str>,
        product_id: Option<&str>,
        page_size: u32,
        before: Option<&CoordinatorHistoryCursor>,
    ) -> Result<CoordinatorChatHistoryPage, Box<Status>> {
        let db = self.work_db.clone();
        let instance = instance_id.map(str::to_owned);
        let product = product_id.map(str::to_owned);
        let cursor = before.cloned();
        tokio::task::spawn_blocking(move || {
            db.fetch_coordinator_instance_history_page(
                cursor.as_ref(),
                product.as_deref(),
                None,
                instance.as_deref(),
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
            directory.path().join("engine.grpc.sock"),
            ClientApiConfig::builder()
                .listen("127.0.0.1:0")
                .tls_dir(tls.clone())
                .build(),
            true,
            store.clone(),
            flags,
            Arc::new(|_| LocalPeerClass::Operator),
            receiver,
            runtime.clone(),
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

async fn spawn_chat() -> LiveChat {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
    let host = Arc::new(MockHost::start(
        dir.path(),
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
        tuning: ServiceTuning::default(),
    })
    .await
    .unwrap();
    wait_live(&service).await;
    LiveChat {
        service,
        _host: host,
        _dir: dir,
    }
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
    let host = fixture
        .runtime
        .instances
        .lock()
        .await
        .get("main")
        .unwrap()
        ._host
        .clone();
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
    tokio::time::sleep(Duration::from_millis(200)).await;
    fixture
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
        .unwrap();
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
    let first = fixture
        .coordinator
        .answer_permission(request(
            AnswerPermissionRequest {
                instance_id: "main".into(),
                generation_id: generation.clone(),
                request_id: "0".into(),
                option_id: "allow-once".into(),
            },
            None,
        ))
        .await;
    assert!(first.is_ok() || first.as_ref().unwrap_err().code() == Code::FailedPrecondition);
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
    assert!(!stopped.returned_to_composer.is_empty() || stopped.cancelled_turn || first.is_ok());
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
    tokio::time::sleep(Duration::from_millis(100)).await;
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
