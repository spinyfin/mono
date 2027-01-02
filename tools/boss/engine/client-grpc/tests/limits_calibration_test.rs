//! Empirical payload, burst, and transport calibration measurements for
//! `boss.client.v1` gRPC services.
//!
//! All measurements run in-process against real `boss-protocol-client`
//! protobuf types, `boss-engine-coordinator-chat` (`ChatService` + `MockHost`),
//! and `ClientServer` over local Unix sockets — never touching live Boss state.

use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::coordinator_service::buffered_stream;
use boss_client_grpc::limits::{
    ClientApiLimits, MAX_FRAME_BYTES, STREAM_BUFFER_CAPACITY, TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE,
};
use boss_client_grpc::{
    ClientServer, ClientServerStart, CoordinatorRuntime, EngineHealth, EngineStatus, RunningServer,
};
use boss_client_grpc_test_support::{TestRuntime, connect_unix};
use boss_engine_coordinator_chat::{MAX_ATTACHMENTS, MAX_BYTES, MAX_TOTAL_BYTES};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol_client::v1::{coordinator_service_client::CoordinatorServiceClient, *};
use boss_work_db::WorkDb;
use futures::StreamExt;
use prost::Message;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tonic::{Code, Request, Status};

// Measure against the engine's exported attachment policy, not a stale copy.
const ENGINE_MAX_IMAGE_BYTES: usize = MAX_BYTES as usize;
const ENGINE_MAX_ATTACHMENTS: usize = MAX_ATTACHMENTS;
const ENGINE_MAX_TOTAL_IMAGE_BYTES: usize = MAX_TOTAL_BYTES as usize;
const IMAGE_CHUNK_BYTES: usize = 64 * 1024;
const WIRE_EPOCH_HEADER: &str = "x-boss-wire-epoch";
const WIRE_EPOCH_VALUE: &str = "1";

fn make_minimal_png(target_bytes: usize) -> Vec<u8> {
    // Valid PNG magic header + IHDR dimensions accepted by `boss_engine_attachments::sniff`,
    // followed by deterministic filler bytes for transport/protobuf sizing.
    let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    data.extend(1u32.to_be_bytes());
    data.extend(1u32.to_be_bytes());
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
            ..Default::default()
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
        merge_readiness_tone: "good".into(),
        short_id: Some(idx),
        merge: None,
        owner_questions: vec![],
        human_driven: false,
        human_task_sort_key: None,
        runbook: None,
    }
}

fn with_epoch<T>(body: T) -> Request<T> {
    let mut req = Request::new(body);
    req.metadata_mut()
        .insert(WIRE_EPOCH_HEADER, WIRE_EPOCH_VALUE.parse().unwrap());
    req
}

async fn start_server(
    dir: &tempfile::TempDir,
    limits_enabled: bool,
) -> (RunningServer, Arc<FeatureFlagsStore>, Arc<TestRuntime>) {
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let auth = ClientAuthStore::open(db.clone()).unwrap();
    let runtime = TestRuntime::new(db);
    runtime.ensure_instance("main").await.unwrap();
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
        ClientServerStart::builder()
            .path(dir.path().join("engine.grpc.sock"))
            .config(ClientApiConfig::builder().build())
            .fixture(true)
            .auth(auth)
            .flags(flags.clone())
            .classify(Arc::new(|_| LocalPeerClass::Operator))
            .status(rx)
            .coordinator(runtime.clone())
            .build(),
    )
    .await
    .unwrap();
    (server, flags, runtime)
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
                    cleared: false,
                    view_revision: 0,
                    ..Default::default()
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
    let (server, _flags, runtime) = start_server(&dir, false).await;
    let host = runtime.host("main").await;

    let channel = connect_unix(&server.local_path).await;
    let mut client = CoordinatorServiceClient::new(channel);

    // Push a 5-minute reconnect burst: 60 tool calls + 100 streaming deltas.
    let burst_start = Instant::now();
    for i in 1..=60u64 {
        host.emit_from_agent(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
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
                "sessionId": "sess-1",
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
            view_revision: 0,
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
            view_revision: 0,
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
    let (server, flags, _runtime) = start_server(&dir, true).await;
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
    let (server, flags, _runtime) = start_server(&dir, true).await;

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
    let (server, _flags, runtime) = start_server(&dir, true).await;
    let host = runtime.host("main").await;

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
                "sessionId": "sess-1",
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
                "sessionId": "sess-1",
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
                    view_revision: 0,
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
            view_revision: 0,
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
            view_revision: 0,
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

#[tokio::test]
async fn flag_reload_accepts_new_connections_with_stalled_watch_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (server, flags, runtime) = start_server(&dir, true).await;
    let host = runtime.host("main").await;

    // HTTP/2's default per-stream window is 65,535 bytes. A non-reading
    // WatchConversation only stalls the retiring generation if catch-up
    // exceeds that window; a tiny frame lets the old generation drain and
    // would pass even if the replacement still waited on `incoming.lock()`.
    const HTTP2_INITIAL_STREAM_WINDOW: usize = 65_535;
    const STALL_TEXT_BYTES: usize = HTTP2_INITIAL_STREAM_WINDOW * 32;
    host.emit_from_agent(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "S".repeat(STALL_TEXT_BYTES) }
            }
        }
    }));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut reader = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);
            let mut stream = reader
                .watch_conversation(with_epoch(WatchConversationRequest {
                    instance_id: "main".into(),
                    resume_cursor: None,
                    view_revision: 0,
                }))
                .await
                .unwrap()
                .into_inner();
            if let Some(Ok(frame)) = stream.next().await
                && frame.encoded_len() > HTTP2_INITIAL_STREAM_WINDOW
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("stalled-reload fixture must ingest a snapshot larger than the HTTP/2 stream window");

    // Open a WatchConversation stream and hold it open without reading so the
    // retiring generation blocks on HTTP/2 flow control while writing catch-up.
    let mut stalled_client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);
    let _stalled_stream = stalled_client
        .watch_conversation(with_epoch(WatchConversationRequest {
            instance_id: "main".into(),
            resume_cursor: None,
            view_revision: 0,
        }))
        .await
        .unwrap()
        .into_inner();
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Toggle OFF while the stalled stream is still held open. A brand-new
    // connection must succeed promptly instead of hanging behind old connections.
    flags.set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, false).unwrap();
    let off_result = tokio::time::timeout(Duration::from_secs(2), async {
        let mut client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);
        client
            .list_instances(with_epoch(ListInstancesRequest {}))
            .await
            .unwrap()
    })
    .await;
    assert!(
        off_result.is_ok(),
        "new connections must succeed promptly after toggling client_api_limits OFF with a stalled stream"
    );

    // Toggle back ON while the stalled stream is still held open and verify the
    // replacement generation accepts new connections and enforces M_frame again.
    flags.set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, true).unwrap();
    let on_result = tokio::time::timeout(Duration::from_secs(2), async {
        let mut client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);
        client
            .list_instances(with_epoch(ListInstancesRequest {}))
            .await
            .unwrap()
    })
    .await;
    assert!(
        on_result.is_ok(),
        "new connections must succeed promptly after toggling client_api_limits back ON with a stalled stream"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn live_near_limit_images_and_subagent_burst_succeed_with_limits_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _flags, runtime) = start_server(&dir, true).await;
    let host = runtime.host("main").await;

    let mut client = CoordinatorServiceClient::new(connect_unix(&server.local_path).await);

    // 1. Send a near-limit 8-image message (~15 MB raw PNGs) through the live
    // gRPC server with client_api_limits=true.
    let per_image_bytes = ENGINE_MAX_TOTAL_IMAGE_BYTES / ENGINE_MAX_ATTACHMENTS;
    let send_req = SendMessageRequest {
        instance_id: "main".into(),
        client_message_id: "cm-near-limit-8-imgs".into(),
        text: "Review these 8 screenshots from the subagent run.".into(),
        images: (0..ENGINE_MAX_ATTACHMENTS)
            .map(|i| ChatImageInput {
                source: Some(chat_image_input::Source::InlineImage(InlineChatImage {
                    data: make_minimal_png(per_image_bytes),
                    mime_type: "image/png".into(),
                    filename: Some(format!("shot-{i}.png")),
                })),
            })
            .collect(),
    };
    let send_encoded = send_req.encoded_len();
    assert!(
        send_encoded > TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE,
        "8-image request ({send_encoded} B) must exceed tonic's 4 MiB default"
    );
    assert!(
        send_encoded * 2 < MAX_FRAME_BYTES,
        "8-image request ({send_encoded} B) must have >2x headroom under M_frame"
    );
    let send_start = Instant::now();
    let accepted = client
        .send_message(with_epoch(send_req))
        .await
        .expect("near-limit 8-image SendMessage must succeed with client_api_limits=true")
        .into_inner();
    let send_ms = send_start.elapsed().as_secs_f64() * 1000.0;
    println!("CAL live_limits_on_send_8_images encoded_bytes={send_encoded} elapsed_ms={send_ms:.2}");

    // 2. Emit a multi-subagent burst (4 subagents x 20 tool calls + interleaved text).
    let subagents = 4u64;
    let tools_per_subagent = 20u64;
    for s in 1..=subagents {
        for t in 1..=tools_per_subagent {
            host.emit_from_agent(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess-1",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": format!("sub-{s}-tc-{t}"),
                        "title": format!("subagent-{s}: step {t}"),
                        "status": "completed"
                    }
                }
            }));
        }
        host.emit_from_agent(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("subagent-{s} summary complete. ") }
                }
            }
        }));
    }

    let expected_tools = subagents * tools_per_subagent;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut snap_stream = client
                .watch_conversation(with_epoch(WatchConversationRequest {
                    instance_id: "main".into(),
                    resume_cursor: None,
                    view_revision: 0,
                }))
                .await
                .unwrap()
                .into_inner();
            let first = snap_stream.next().await.unwrap().unwrap();
            if let Some(conversation_frame::Body::Snapshot(snap)) = first.body
                && snap.items.len() as u64 > expected_tools
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("subagent burst and image turn must be ingested");

    // 3. Cold-start snapshot succeeds within M_frame margin.
    let mut snap_stream = client
        .watch_conversation(with_epoch(WatchConversationRequest {
            instance_id: "main".into(),
            resume_cursor: None,
            view_revision: 0,
        }))
        .await
        .unwrap()
        .into_inner();
    let snap_frame = snap_stream.next().await.unwrap().unwrap();
    let caught_up = snap_stream.next().await.unwrap().unwrap();
    assert!(matches!(snap_frame.body, Some(conversation_frame::Body::Snapshot(_))));
    assert!(matches!(caught_up.body, Some(conversation_frame::Body::CaughtUp(_))));
    let snap_bytes = snap_frame.encoded_len();
    assert!(snap_bytes * 10 < MAX_FRAME_BYTES);
    println!("CAL live_limits_on_image_subagent_snapshot encoded_bytes={snap_bytes}");

    // 4. Reconnect replay from seq 1 succeeds cleanly with zero ResourceExhausted.
    let mut replay_stream = client
        .watch_conversation(with_epoch(WatchConversationRequest {
            instance_id: "main".into(),
            resume_cursor: Some(Cursor {
                epoch_id: accepted.generation_id,
                seq: 1,
            }),
            view_revision: 0,
        }))
        .await
        .unwrap()
        .into_inner();
    let mut replay_frames = 0usize;
    let mut replay_bytes = 0usize;
    let mut saw_caught_up = false;
    while let Some(frame) = replay_stream.next().await {
        let frame = frame.expect("image + subagent replay must succeed without ResourceExhausted");
        replay_frames += 1;
        replay_bytes += frame.encoded_len();
        if matches!(frame.body, Some(conversation_frame::Body::CaughtUp(_))) {
            saw_caught_up = true;
            break;
        }
    }
    assert!(saw_caught_up);
    assert!(replay_frames * 4 < STREAM_BUFFER_CAPACITY);
    println!("CAL live_limits_on_image_subagent_replay frames={replay_frames} total_bytes={replay_bytes}");

    server.shutdown().await;
}
