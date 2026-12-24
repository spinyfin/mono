//! Empirical payload, burst, and transport calibration measurements for
//! `boss.client.v1` gRPC services.
//!
//! All measurements run in-process against real `boss-protocol-client`
//! protobuf types, `boss-engine-coordinator-chat` (`ChatService` + `MockHost`),
//! and `ClientServer` over local Unix sockets — never touching live Boss state.

use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::coordinator_service::{InstanceSnapshot, buffered_stream};
use boss_client_grpc::limits::{
    ClientApiLimits, MAX_FRAME_BYTES, STREAM_BUFFER_CAPACITY, TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE,
};
use boss_client_grpc::{ClientServer, CoordinatorRuntime, EngineHealth, EngineStatus, RunningServer};
use boss_engine_coordinator_chat::{
    ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
};
use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol::CoordinatorChatHistoryPage;
use boss_protocol_client::v1::{coordinator_service_client::CoordinatorServiceClient, *};
use boss_work_db::{CoordinatorHistoryCursor, WorkDb};
use futures::StreamExt;
use hyper_util::rt::TokioIo;
use prost::Message;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};
use tonic::{
    Code, Request, Status,
    transport::{Channel, Endpoint},
};

// Mirrors `tools/boss/engine/coordinator-chat/src/images.rs` constants so the
// measurement reflects the engine's actual attachment policy.
const ENGINE_MAX_IMAGE_BYTES: usize = 3_750_000;
const ENGINE_MAX_ATTACHMENTS: usize = 8;
const ENGINE_MAX_TOTAL_IMAGE_BYTES: usize = 15_000_000;
const IMAGE_CHUNK_BYTES: usize = 64 * 1024;
const WIRE_EPOCH_HEADER: &str = "x-boss-wire-epoch";
const WIRE_EPOCH_VALUE: &str = "1";

fn make_minimal_png(target_bytes: usize) -> Vec<u8> {
    // Valid PNG magic header followed by deterministic filler bytes for
    // transport/protobuf sizing (image sniffing happens inside `images.rs`).
    let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    data.resize(target_bytes, 0xAB);
    data
}

fn synthetic_chat_item(seq: u64, text_len: usize, with_tool_output: bool) -> ChatItem {
    let body = if with_tool_output {
        chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::ToolCall as i32,
            title: "run_command: bazel test //tools/boss/engine/client-grpc/...".into(),
            text: "x".repeat(text_len),
            status: "Completed".into(),
            parent_item_id: Some(format!("agent-{}", seq / 5)),
            tool_call_id: Some(format!("tool-{seq}")),
        })
    } else {
        chat_item::Body::Message(ChatMessage {
            role: if seq.is_multiple_of(2) {
                MessageRole::Coordinator as i32
            } else {
                MessageRole::User as i32
            },
            text: "m".repeat(text_len),
            client_message_id: Some(format!("msg-{seq}")),
            images: vec![],
            sender: None,
        })
    };
    ChatItem {
        id: format!("item-{seq}"),
        seq,
        updated_seq: seq,
        timestamp_ms: 1_766_540_000_000 + seq * 1_000,
        body: Some(body),
    }
}

fn synthetic_navigator_card(idx: u64, section: NavigatorSection, title_len: usize) -> NavigatorCard {
    NavigatorCard {
        root_id: format!("task_root_{idx:05}"),
        product_id: "prod_mono".into(),
        title: format!("Task #{idx}: {}", "w".repeat(title_len)),
        section: section as i32,
        sort_key: format!("0001:{idx:08}"),
        reason_label: "CI passing; review approved".into(),
        activities: vec![NavigatorActivity {
            execution_id: format!("exec_{idx:05}"),
            work_item_id: format!("task_{idx:05}"),
            run_id: Some(format!("run_{idx:05}")),
            label: "Running bazel test".into(),
            started_at_ms: Some(1_766_540_000_000),
        }],
        pr_url: Some(format!("https://github.com/spinyfin/mono/pull/{idx}")),
        ci_status: "SUCCESS".into(),
        merge_readiness: "READY".into(),
        short_id: Some(idx),
    }
}

struct LiveChat {
    service: ChatService,
    _host: Arc<MockHost>,
}

struct BenchRuntime {
    instances: Mutex<HashMap<String, (tempfile::TempDir, Option<LiveChat>)>>,
}

impl BenchRuntime {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            instances: Mutex::new(HashMap::new()),
        })
    }

    async fn start_instance(&self, instance_id: &str) -> (ChatService, Arc<MockHost>) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).ok();
        let store = GenerationStore::new(dir.path().join("chat"));
        let generation = store.create().unwrap();
        let host = Arc::new(MockHost::start(
            generation.dir(),
            generation.wire_path(),
            session_established_records("sess-bench"),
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
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut status = service.status();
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
        .expect("service reached Live");
        self.instances.lock().await.insert(
            instance_id.to_owned(),
            (
                dir,
                Some(LiveChat {
                    service: service.clone(),
                    _host: host.clone(),
                }),
            ),
        );
        (service, host)
    }
}

#[async_trait::async_trait]
impl CoordinatorRuntime for BenchRuntime {
    async fn list_instances(&self) -> Result<Vec<InstanceSnapshot>, Box<Status>> {
        let map = self.instances.lock().await;
        Ok(map
            .iter()
            .filter_map(|(id, (_, live))| {
                let svc = &live.as_ref()?.service;
                Some(InstanceSnapshot {
                    instance_id: id.clone(),
                    generation_id: svc.generation_id().to_owned(),
                    display_name: id.clone(),
                    state: boss_protocol::CoordinatorChatConnectionState::default(),
                })
            })
            .collect())
    }

    async fn ensure_instance(&self, instance_id: &str) -> Result<InstanceSnapshot, Box<Status>> {
        let list = self.list_instances().await?;
        list.into_iter()
            .find(|s| s.instance_id == instance_id)
            .ok_or_else(|| Status::not_found("instance not seeded").into())
    }

    async fn live_or_ensure(&self, instance_id: &str) -> Result<ChatService, Box<Status>> {
        self.live(instance_id)
            .await?
            .ok_or_else(|| Status::not_found("instance not live").into())
    }

    async fn live(&self, instance_id: &str) -> Result<Option<ChatService>, Box<Status>> {
        Ok(self
            .instances
            .lock()
            .await
            .get(instance_id)
            .and_then(|(_, live)| live.as_ref().map(|l| l.service.clone())))
    }

    async fn read_generation_image(
        &self,
        _instance_id: &str,
        _generation_id: &str,
        _image_id: &str,
    ) -> Result<(Vec<u8>, boss_engine_coordinator_chat::PromptImageRef), Box<Status>> {
        Err(Status::not_found("no image").into())
    }

    async fn recreate(
        &self,
        instance_id: &str,
        _expected_generation_id: &str,
    ) -> Result<InstanceSnapshot, Box<Status>> {
        self.ensure_instance(instance_id).await
    }

    async fn stop_instance(&self, _instance_id: &str) -> Result<(), Box<Status>> {
        Ok(())
    }

    async fn list_history(
        &self,
        _instance_id: Option<&str>,
        _product_id: Option<&str>,
        _page_size: u32,
        _before: Option<&CoordinatorHistoryCursor>,
    ) -> Result<CoordinatorChatHistoryPage, Box<Status>> {
        Ok(CoordinatorChatHistoryPage {
            items: vec![],
            session_dividers: vec![],
            next_cursor: None,
            item_threads: vec![],
        })
    }
}

async fn connect_unix(path: &Path) -> Channel {
    let owned = path.to_owned();
    Endpoint::try_from("http://[::]:50051")
        .unwrap()
        .connect_with_connector(tower::service_fn(move |_| {
            let owned = owned.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(tokio::net::UnixStream::connect(owned).await?)) }
        }))
        .await
        .unwrap()
}

fn with_epoch<T>(body: T) -> Request<T> {
    let mut req = Request::new(body);
    req.metadata_mut()
        .insert(WIRE_EPOCH_HEADER, WIRE_EPOCH_VALUE.parse().unwrap());
    req
}

async fn start_server(
    dir: &tempfile::TempDir,
    runtime: Arc<BenchRuntime>,
    limits_enabled: bool,
) -> (RunningServer, Arc<FeatureFlagsStore>) {
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let auth = ClientAuthStore::open(db).unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, limits_enabled)
        .unwrap();
    let (_tx, rx) = watch::channel(EngineStatus {
        health: EngineHealth::Healthy as i32,
        health_message: String::new(),
        dispatch_paused: false,
        products: vec![],
        engine_version: "bench".into(),
    });
    let server = ClientServer::start_with_coordinator(
        dir.path().join("engine.grpc.sock"),
        ClientApiConfig::builder().build(),
        true,
        auth,
        flags.clone(),
        Arc::new(|_| LocalPeerClass::Operator),
        rx,
        runtime,
    )
    .await
    .unwrap();
    (server, flags)
}

#[test]
fn measure_protobuf_payload_sizes() {
    // 1. Cold-start ConversationSnapshot across session sizes.
    let mut max_conversation_snapshot_bytes = 0usize;
    for (label, turns, msg_bytes, tool_bytes) in [
        ("typical_20_turns", 20u64, 512usize, 1024usize),
        ("active_100_turns", 100u64, 768usize, 2048usize),
        ("heavy_250_items_with_tool_output", 250u64, 1024usize, 4096usize),
        ("extreme_500_items_with_8k_tools", 500u64, 1500usize, 8192usize),
    ] {
        let items: Vec<ChatItem> = (1..=turns)
            .map(|seq| synthetic_chat_item(seq, if seq % 3 == 0 { tool_bytes } else { msg_bytes }, seq % 3 == 0))
            .collect();
        let snap = ConversationFrame {
            cursor: Some(Cursor {
                epoch_id: "gen-2026-12-24-001".into(),
                seq: turns,
            }),
            body: Some(conversation_frame::Body::Snapshot(ConversationSnapshot {
                items,
                state: Some(ConversationState {
                    phase: ConversationPhase::Working as i32,
                    failure_message: String::new(),
                    cancel_requested: false,
                    model: "claude-opus-4-6".into(),
                    agent_name: "claude-code".into(),
                }),
                in_progress: Some(InProgressMessage {
                    item_id: format!("item-{}", turns + 1),
                    started_seq: turns + 1,
                    updated_seq: turns + 1,
                    role: MessageRole::Coordinator as i32,
                    text: "a".repeat(2048),
                }),
                reset_reason: ResetReason::Unspecified as i32,
            })),
        };
        let encoded_bytes = snap.encoded_len();
        max_conversation_snapshot_bytes = max_conversation_snapshot_bytes.max(encoded_bytes);
        println!("CAL conversation_snapshot label={label} items={turns} encoded_bytes={encoded_bytes}");
    }

    // 2. Cold-start NavigatorSnapshot across active-product card counts.
    let mut max_navigator_snapshot_bytes = 0usize;
    for (label, count) in [
        ("small_product_20_cards", 20u64),
        ("busy_product_100_cards", 100u64),
        ("large_product_500_cards", 500u64),
        ("extreme_product_1500_cards", 1500u64),
    ] {
        let cards: Vec<NavigatorCard> = (1..=count)
            .map(|i| {
                synthetic_navigator_card(
                    i,
                    if i % 3 == 0 {
                        NavigatorSection::Ready
                    } else {
                        NavigatorSection::Working
                    },
                    64,
                )
            })
            .collect();
        let frame = NavigatorFrame {
            cursor: Some(Cursor {
                epoch_id: "proj-epoch-uuid-v4-placeholder".into(),
                seq: count,
            }),
            body: Some(navigator_frame::Body::Snapshot(NavigatorSnapshot {
                cards,
                reset_reason: ResetReason::Unspecified as i32,
            })),
        };
        let encoded_bytes = frame.encoded_len();
        max_navigator_snapshot_bytes = max_navigator_snapshot_bytes.max(encoded_bytes);
        println!("CAL navigator_snapshot label={label} cards={count} encoded_bytes={encoded_bytes}");
    }

    // 3. Single NavigatorDelta carrying 1, 10, 64, and 256 affected cards.
    for count in [1u64, 10, 64, 256] {
        let frame = NavigatorFrame {
            cursor: Some(Cursor {
                epoch_id: "proj-epoch-uuid-v4-placeholder".into(),
                seq: 1000 + count,
            }),
            body: Some(navigator_frame::Body::Delta(NavigatorDelta {
                base_seq: 1000,
                upserted_cards: (1..=count)
                    .map(|i| synthetic_navigator_card(i, NavigatorSection::Working, 64))
                    .collect(),
                removed_root_ids: (1..=count / 4).map(|i| format!("task_old_{i:05}")).collect(),
            })),
        };
        println!(
            "CAL navigator_delta cards={count} encoded_bytes={}",
            frame.encoded_len()
        );
    }

    // 4. Image attachment requests governed by coordinator-chat/src/images.rs limits.
    let single_max_img = UploadChatImageRequest {
        instance_id: "device:iphone-01".into(),
        client_upload_id: "upload-1".into(),
        image: Some(InlineChatImage {
            data: make_minimal_png(ENGINE_MAX_IMAGE_BYTES),
            mime_type: "image/png".into(),
            filename: Some("screenshot.png".into()),
        }),
    };
    println!(
        "CAL upload_chat_image_single_max raw_bytes={} encoded_bytes={}",
        ENGINE_MAX_IMAGE_BYTES,
        single_max_img.encoded_len()
    );

    let per_image_8 = ENGINE_MAX_TOTAL_IMAGE_BYTES / ENGINE_MAX_ATTACHMENTS;
    let send_max_8_imgs = SendMessageRequest {
        instance_id: "device:iphone-01".into(),
        client_message_id: "client-msg-max-images".into(),
        text: "p".repeat(16 * 1024),
        images: (0..ENGINE_MAX_ATTACHMENTS)
            .map(|i| ChatImageInput {
                source: Some(chat_image_input::Source::InlineImage(InlineChatImage {
                    data: make_minimal_png(per_image_8),
                    mime_type: "image/png".into(),
                    filename: Some(format!("photo-{i}.png")),
                })),
            })
            .collect(),
    };
    println!(
        "CAL send_message_8_images_max_total raw_image_bytes={} text_bytes={} encoded_bytes={}",
        per_image_8 * ENGINE_MAX_ATTACHMENTS,
        16 * 1024,
        send_max_8_imgs.encoded_len()
    );

    let chunk = ChatImageChunk {
        image: Some(ChatImage {
            image_id: "img_0123456789abcdef.png".into(),
            mime_type: "image/png".into(),
            filename: Some("photo-0.png".into()),
            byte_len: ENGINE_MAX_IMAGE_BYTES as u64,
            pixel_width: 3024,
            pixel_height: 4032,
        }),
        offset: 0,
        data: vec![0xAB; IMAGE_CHUNK_BYTES],
        eof: false,
    };
    println!("CAL chat_image_chunk_64kib encoded_bytes={}", chunk.encoded_len());

    // Assert calibrated M_frame keeps generous headroom over every peak.
    assert!(send_max_8_imgs.encoded_len() * 2 < MAX_FRAME_BYTES);
    assert!(max_conversation_snapshot_bytes * 17 < MAX_FRAME_BYTES);
    assert!(max_navigator_snapshot_bytes * 70 < MAX_FRAME_BYTES);
    assert!(single_max_img.encoded_len() < TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE);
    assert!(send_max_8_imgs.encoded_len() > TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE);
}

#[tokio::test]
async fn measure_live_tonic_defaults_and_reconnect_burst() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = BenchRuntime::new();
    let (_svc, host) = runtime.start_instance("main").await;
    let (server, _flags) = start_server(&dir, runtime, false).await;

    let channel = connect_unix(&server.local_path).await;
    let mut client = CoordinatorServiceClient::new(channel);

    // Push a 5-minute reconnect burst: 60 tool calls + 100 streaming deltas.
    let burst_start = Instant::now();
    for i in 1..=60u64 {
        host.emit_from_agent(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-bench",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("tc-{i}"),
                    "title": format!("run step {i}"),
                    "status": "completed"
                }
            }
        }));
    }
    for i in 1..=100u64 {
        host.emit_from_agent(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-bench",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("delta-{i} ") }
                }
            }
        }));
    }
    tokio::time::sleep(Duration::from_millis(350)).await;

    // 1. Cold start snapshot after the burst.
    let mut stream = client
        .watch_conversation(with_epoch(WatchConversationRequest {
            instance_id: "main".into(),
            resume_cursor: None,
        }))
        .await
        .unwrap()
        .into_inner();
    let first_frame = stream.next().await.unwrap().unwrap();
    let caught_up = stream.next().await.unwrap().unwrap();
    let elapsed_ms = burst_start.elapsed().as_secs_f64() * 1000.0;
    let epoch = first_frame.cursor.as_ref().unwrap().epoch_id.clone();
    assert!(matches!(first_frame.body, Some(conversation_frame::Body::Snapshot(_))));
    assert!(matches!(caught_up.body, Some(conversation_frame::Body::CaughtUp(_))));
    assert!(first_frame.encoded_len() * 10 < MAX_FRAME_BYTES);
    println!(
        "CAL live_cold_start_after_burst encoded_bytes={} elapsed_ms={elapsed_ms:.2}",
        first_frame.encoded_len()
    );

    // 2. Reconnect catch-up burst from seq 1.
    let reconnect_start = Instant::now();
    let mut replay_stream = client
        .watch_conversation(with_epoch(WatchConversationRequest {
            instance_id: "main".into(),
            resume_cursor: Some(Cursor {
                epoch_id: epoch,
                seq: 1,
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut replay_frames = 0usize;
    let mut replay_bytes = 0usize;
    while let Some(frame) = replay_stream.next().await {
        let frame = frame.unwrap();
        replay_frames += 1;
        replay_bytes += frame.encoded_len();
        if matches!(frame.body, Some(conversation_frame::Body::CaughtUp(_))) {
            break;
        }
    }
    assert!(replay_frames * 4 < STREAM_BUFFER_CAPACITY);
    println!(
        "CAL live_reconnect_replay frames={replay_frames} total_bytes={replay_bytes} elapsed_ms={:.2}",
        reconnect_start.elapsed().as_secs_f64() * 1000.0
    );

    // 3. When client_api_limits is disabled, tonic's 4 MiB default rejects >4 MiB.
    let oversized = client
        .upload_chat_image(with_epoch(UploadChatImageRequest {
            instance_id: "main".into(),
            client_upload_id: "over-4mib".into(),
            image: Some(InlineChatImage {
                data: make_minimal_png(4 * 1024 * 1024 + 1024),
                mime_type: "image/png".into(),
                filename: Some("big.png".into()),
            }),
        }))
        .await;
    let err = oversized.expect_err("default tonic 4 MiB decode limit should reject >4 MiB");
    println!(
        "CAL tonic_default_decode_limit_error code={:?} message={}",
        err.code(),
        err.message()
    );
    assert_eq!(err.code(), Code::OutOfRange);

    server.shutdown().await;
}

#[tokio::test]
async fn calibrated_limits_allow_large_uploads_and_shed_stalled_streams() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = BenchRuntime::new();
    runtime.start_instance("main").await;
    let (server, flags) = start_server(&dir, runtime, true).await;
    assert_eq!(ClientApiLimits::for_flags(&flags), Some(ClientApiLimits::CALIBRATED));

    let channel = connect_unix(&server.local_path).await;
    let mut client = CoordinatorServiceClient::new(channel);

    // With client_api_limits enabled, a >4 MiB payload clears tonic's decoder
    // (application-level image validation may still reject filler bytes, but
    // never with tonic's Code::OutOfRange decode-limit error).
    let result = client
        .upload_chat_image(with_epoch(UploadChatImageRequest {
            instance_id: "main".into(),
            client_upload_id: "over-4mib-enabled".into(),
            image: Some(InlineChatImage {
                data: make_minimal_png(4 * 1024 * 1024 + 1024),
                mime_type: "image/png".into(),
                filename: Some("big.png".into()),
            }),
        }))
        .await;
    if let Err(status) = result {
        assert_ne!(
            status.code(),
            Code::OutOfRange,
            "calibrated M_frame must not reject a 4.001 MiB frame: {status}"
        );
    }

    // Slow subscriber overflowing B_stream terminates with Code::ResourceExhausted.
    let items: Vec<Result<u32, Status>> = (0..20).map(Ok).collect();
    let source = Box::pin(futures::stream::iter(items));
    let mut bounded = buffered_stream(source, 2, flags.clone());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut saw_resource_exhausted = false;
    while let Some(item) = bounded.next().await {
        if let Err(status) = item
            && status.code() == Code::ResourceExhausted
        {
            saw_resource_exhausted = true;
            break;
        }
    }
    assert!(
        saw_resource_exhausted,
        "overflowing buffered_stream must return ResourceExhausted when client_api_limits is enabled"
    );

    // Flipping client_api_limits off disables B_stream shedding immediately.
    flags.set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, false).unwrap();
    let items: Vec<Result<u32, Status>> = (0..20).map(Ok).collect();
    let source = Box::pin(futures::stream::iter(items));
    let unbounded = buffered_stream(source, 2, flags.clone());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let collected: Vec<u32> = unbounded.map(|r| r.unwrap()).collect().await;
    assert_eq!(collected.len(), 20);

    // Terminal errors arriving on a full buffer must not be replaced by ResourceExhausted.
    flags.set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, true).unwrap();
    let mut with_terminal: Vec<Result<u32, Status>> = (0..2).map(Ok).collect();
    with_terminal.push(Err(Status::unauthenticated("device revoked")));
    let source = Box::pin(futures::stream::iter(with_terminal));
    let mut bounded_terminal = buffered_stream(source, 2, flags.clone());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut terminal_code = None;
    while let Some(item) = bounded_terminal.next().await {
        if let Err(status) = item {
            terminal_code = Some(status.code());
            break;
        }
    }
    assert_eq!(
        terminal_code,
        Some(Code::Unauthenticated),
        "terminal errors on a full buffer must be preserved instead of replaced with ResourceExhausted"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn live_toggle_client_api_limits_reloads_max_frame_size_without_restart() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = BenchRuntime::new();
    runtime.start_instance("main").await;
    let (server, flags) = start_server(&dir, runtime, true).await;

    let oversized_request = || {
        with_epoch(UploadChatImageRequest {
            instance_id: "main".into(),
            client_upload_id: "live-toggle".into(),
            image: Some(InlineChatImage {
                data: make_minimal_png(4 * 1024 * 1024 + 1024),
                mime_type: "image/png".into(),
                filename: Some("big.png".into()),
            }),
        })
    };

    // 1. ON: >4 MiB clears tonic's decoder.
    let mut client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);
    if let Err(status) = client.upload_chat_image(oversized_request()).await {
        assert_ne!(status.code(), Code::OutOfRange, "ON must allow >4 MiB: {status}");
    }

    // 2. Flip OFF on the running server: tonic reverts to 4 MiB decode default with no restart.
    flags.set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, false).unwrap();
    let mut saw_out_of_range = false;
    for _ in 0..40 {
        let mut client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);
        if let Err(status) = client.upload_chat_image(oversized_request()).await
            && status.code() == Code::OutOfRange
        {
            saw_out_of_range = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        saw_out_of_range,
        "disabling client_api_limits must revert M_frame to tonic's 4 MiB default without restart"
    );

    // 3. Flip back ON on the running server: >4 MiB clears tonic's decoder again.
    flags.set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, true).unwrap();
    let mut cleared_again = false;
    for _ in 0..40 {
        let mut client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);
        match client.upload_chat_image(oversized_request()).await {
            Ok(_) => {
                cleared_again = true;
                break;
            }
            Err(status) if status.code() != Code::OutOfRange && status.code() != Code::Unavailable => {
                cleared_again = true;
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    assert!(
        cleared_again,
        "re-enabling client_api_limits must restore calibrated M_frame without restart"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn live_cold_start_and_large_replay_succeed_with_limits_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = BenchRuntime::new();
    let (_svc, host) = runtime.start_instance("main").await;
    let (server, _flags) = start_server(&dir, runtime, true).await;

    let mut client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);

    // Emit more than STREAM_BUFFER_CAPACITY (1,024) distinct tool calls through
    // the real MockHost -> ChatService -> WatchConversation path.
    let tool_count = STREAM_BUFFER_CAPACITY as u64 + 176;
    let burst_start = Instant::now();
    for i in 1..=tool_count {
        host.emit_from_agent(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-bench",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("tc-large-{i}"),
                    "title": format!("subagent step {i}"),
                    "status": "completed"
                }
            }
        }));
    }
    for i in 1..=100u64 {
        host.emit_from_agent(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-bench",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("delta-{i} ") }
                }
            }
        }));
    }

    // Wait for ChatService to ingest all emitted tool calls.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut snap_stream = client
                .watch_conversation(with_epoch(WatchConversationRequest {
                    instance_id: "main".into(),
                    resume_cursor: None,
                }))
                .await
                .unwrap()
                .into_inner();
            let first = snap_stream.next().await.unwrap().unwrap();
            if let Some(conversation_frame::Body::Snapshot(snap)) = first.body
                && snap.items.len() as u64 >= tool_count
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("all tool calls ingested by ChatService");

    // 1. Cold start snapshot with client_api_limits=true.
    let mut stream = client
        .watch_conversation(with_epoch(WatchConversationRequest {
            instance_id: "main".into(),
            resume_cursor: None,
        }))
        .await
        .unwrap()
        .into_inner();
    let first_frame = stream.next().await.unwrap().unwrap();
    let caught_up = stream.next().await.unwrap().unwrap();
    let epoch = first_frame.cursor.as_ref().unwrap().epoch_id.clone();
    assert!(matches!(first_frame.body, Some(conversation_frame::Body::Snapshot(_))));
    assert!(matches!(caught_up.body, Some(conversation_frame::Body::CaughtUp(_))));
    assert!(first_frame.encoded_len() * 10 < MAX_FRAME_BYTES);
    println!(
        "CAL live_limits_on_cold_start_large items={} encoded_bytes={} elapsed_ms={:.2}",
        tool_count,
        first_frame.encoded_len(),
        burst_start.elapsed().as_secs_f64() * 1000.0
    );

    // 2. Reconnect catch-up replay of >B_stream frames with client_api_limits=true.
    let replay_start = Instant::now();
    let mut replay_stream = client
        .watch_conversation(with_epoch(WatchConversationRequest {
            instance_id: "main".into(),
            resume_cursor: Some(Cursor {
                epoch_id: epoch,
                seq: 1,
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut replay_frames = 0usize;
    let mut replay_bytes = 0usize;
    let mut saw_caught_up = false;
    while let Some(frame) = replay_stream.next().await {
        let frame = frame.expect("large catch-up replay must not fail with ResourceExhausted");
        replay_frames += 1;
        replay_bytes += frame.encoded_len();
        if matches!(frame.body, Some(conversation_frame::Body::CaughtUp(_))) {
            saw_caught_up = true;
            break;
        }
    }
    assert!(saw_caught_up, "large catch-up replay must reach CaughtUp");
    assert!(
        replay_frames > STREAM_BUFFER_CAPACITY,
        "regression must actually exceed B_stream ({STREAM_BUFFER_CAPACITY}), got {replay_frames}"
    );
    println!(
        "CAL live_limits_on_large_replay frames={replay_frames} total_bytes={replay_bytes} elapsed_ms={:.2}",
        replay_start.elapsed().as_secs_f64() * 1000.0
    );

    server.shutdown().await;
}
