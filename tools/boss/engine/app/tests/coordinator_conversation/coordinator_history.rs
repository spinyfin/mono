//! Integration tests for perpetual coordinator chat history archival,
//! fail-closed redaction, durable media storage, per-product attribution,
//! cursor-paginated `FetchHistory`, kill-switch gating, and idempotent startup
//! import across surviving ACP generations, Claude transcripts, and Codex
//! rollouts.

use boss_work_db::WorkDbTestCreators;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::app::coordinator_chat::handle_coordinator_chat;
use crate::app::coordinator_history::{
    COORDINATOR_CHAT_MEDIA_DIR_NAME, HistoryImportSourceOverrides, archive_live_items_blocking,
    coordinator_chat_media_root, live_session_metadata, run_startup_history_import,
};
use boss_engine_coordinator_chat::{
    ConversationRedactor, CredentialRedactor, Direction, GenerationStore, REDACTED_PLACEHOLDER, RedactionError,
    WireRecord,
};
use boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext;
use boss_engine_storage_values::HandoffState;
use boss_protocol::{
    CoordinatorBackend, CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageImage,
    CoordinatorChatMessageItem, CoordinatorChatMessageRole, CoordinatorChatNoticeItem, CoordinatorChatNoticeKind,
    CoordinatorChatOperation, CoordinatorChatOutcome, CoordinatorChatTurnBoundaryItem, CreateChoreInput,
    CreateProductInput,
};
use boss_work_db::CoordinatorDriver;

fn dispatch(state: &TestServer, sink: &Arc<SessionSink>, session_id: &str) -> Dispatch {
    state.dispatch_ctx(sink, session_id, "req-hist")
}

async fn ask_chat(state: &TestServer, session_id: &str, operation: CoordinatorChatOperation) -> FrontendEvent {
    let sink = make_session_sink();
    handle_coordinator_chat(
        dispatch(state, &sink, session_id),
        FrontendRequest::CoordinatorChat { operation },
    )
    .await;
    sink.close();
    sink.next().await.expect("handler must emit response").payload
}

async fn fetch_history_page(
    state: &TestServer,
    before_cursor: Option<String>,
    product_id: Option<String>,
    limit: u32,
) -> boss_protocol::CoordinatorChatHistoryPage {
    match ask_chat(
        state,
        "session-app",
        CoordinatorChatOperation::FetchHistory {
            thread_id: None,
            before_cursor,
            product_id,
            limit,
        },
    )
    .await
    {
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::History(page),
        } => *page,
        other => panic!("expected CoordinatorChatOutcome::History, got {other:?}"),
    }
}

struct AlwaysFailRedactor;
impl ConversationRedactor for AlwaysFailRedactor {
    fn redact_message(&self, _text: &str, _secrets: &CredentialRedactor) -> Result<Option<String>, RedactionError> {
        Err(RedactionError::Failed("forced redaction failure".to_owned()))
    }
}

#[tokio::test]
async fn fetch_history_enforces_app_session_validates_cursor_and_respects_kill_switch() {
    let (state, _dir) = test_server_state();
    state
        .register_app_session("session-app".into(), make_session_sink())
        .await;

    // Non-app session is denied.
    match ask_chat(
        &state,
        "session-cli",
        CoordinatorChatOperation::FetchHistory {
            thread_id: None,
            before_cursor: None,
            product_id: None,
            limit: 10,
        },
    )
    .await
    {
        FrontendEvent::Error { message } => assert!(message.contains("only the app session"), "{message}"),
        other => panic!("expected Error for non-app session, got {other:?}"),
    }

    // App session succeeds even when no live ChatService is running.
    let empty = fetch_history_page(&state, None, None, 10).await;
    assert!(empty.items.is_empty());
    assert!(empty.session_dividers.is_empty());
    assert!(empty.next_cursor.is_none());

    // Malformed cursor surfaces a typed error.
    match ask_chat(
        &state,
        "session-app",
        CoordinatorChatOperation::FetchHistory {
            thread_id: None,
            before_cursor: Some("bad-cursor".into()),
            product_id: None,
            limit: 10,
        },
    )
    .await
    {
        FrontendEvent::Error { message } => assert!(message.contains("invalid before_cursor"), "{message}"),
        other => panic!("expected invalid cursor error, got {other:?}"),
    }

    // Turning off `coordinator_persistent_history` returns an empty page cleanly.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG, false)
        .unwrap();
    let disabled = fetch_history_page(&state, Some("bad-cursor".into()), None, 10).await;
    assert!(disabled.items.is_empty());
    assert!(disabled.next_cursor.is_none());
}

#[tokio::test]
async fn live_archival_records_provenance_redacts_secrets_omits_control_prompts_and_preserves_media() {
    let (state, dir) = test_server_state();
    state
        .register_app_session("session-app".into(), make_session_sink())
        .await;

    let store_root = dir.path().join("coordinator-chat");
    let store = GenerationStore::new(&store_root);
    let generation = store.create().unwrap();
    let gen_id = generation.id().to_owned();
    state.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .generation_store_root_override(store_root.clone())
            .build(),
    ));

    // Seed two products and a work item on product B.
    let prod_a = state
        .work_db
        .create_product(CreateProductInput::builder().name("Alpha").build())
        .unwrap();
    let prod_b = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Beta")
                .repo_remote_url("https://github.com/spinyfin/beta.git")
                .build(),
        )
        .unwrap();
    let chore_b = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(prod_b.id.clone())
                .name("Fix beta build")
                .description("desc")
                .build(),
        )
        .unwrap();
    let short_b = chore_b.short_id.expect("chore short_id");

    // Record active session provenance + handoff brief (which must remain untouched).
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver(
            "boss-coordinator",
            "tok-live-1",
            ("opus", None),
            (CoordinatorDriver::Claude, Some("2.1.0")),
            CoordinatorBackend::Chat,
            (Some(gen_id.as_str()), None, Some("recreate_operator_reset")),
        )
        .unwrap();
    let handoff = state
        .work_db
        .set_coordinator_handoff("- active world fact: do not touch prod", "tok-prev", 1_795_000_000)
        .unwrap();
    let auth_secret = state
        .work_db
        .coordinator_handoff_authorization()
        .unwrap()
        .expect("authorization credential minted");

    // Stage a real image under the generation directory.
    fs::create_dir_all(generation.images_dir()).unwrap();
    let img_bytes = b"\x89PNG\r\n\x1a\nfake-png-bytes-for-media-test";
    let gen_img_path = generation.images_dir().join("1-0.image");
    fs::write(&gen_img_path, img_bytes).unwrap();

    // Capture selected product (Alpha) at Send time.
    assert!(
        state
            .record_selected_product("session-app", Some(prod_a.id.clone()))
            .await
    );
    let mut send_products = HashMap::new();
    send_products.insert("cm-1".to_owned(), prod_a.id.clone());

    let items = vec![
        // Engine control prompt must be omitted.
        CoordinatorChatItem {
            id: "ctrl-auth".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 1_795_000_100_000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Engine)
                    .text(format!(
                        "[Boss handoff authorization id=auth-1] write_token={auth_secret}"
                    ))
                    .hidden_from_chat(true)
                    .build(),
            ),
        },
        // Reset control prompt must also be omitted even without hidden_from_chat.
        CoordinatorChatItem {
            id: "ctrl-reset".into(),
            seq: 2,
            updated_seq: 2,
            ts_ms: 1_795_000_101_000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Engine)
                    .text("[Boss reset request id=reset-1] write handoff now")
                    .build(),
            ),
        },
        // Turn 1: selected product Alpha + explicit mention of Beta's chore + secret + image.
        CoordinatorChatItem {
            id: "user-3".into(),
            seq: 3,
            updated_seq: 3,
            ts_ms: 1_795_000_200_000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text(format!(
                        "Look at {}/T{short_b} with secret {auth_secret} and github_pat_1234567890abcdefghijkl",
                        prod_b.slug
                    ))
                    .client_message_id("cm-1")
                    .images(vec![
                        CoordinatorChatMessageImage::builder()
                            .path("images/1-0.image")
                            .mime_type("image/png")
                            .filename(format!("shot-{auth_secret}.png"))
                            .byte_len(img_bytes.len() as u64)
                            .build(),
                    ])
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "msg-4".into(),
            seq: 4,
            updated_seq: 4,
            ts_ms: 1_795_000_205_000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Coordinator)
                    .text("Investigated Beta build failure.")
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "turn-5".into(),
            seq: 5,
            updated_seq: 5,
            ts_ms: 1_795_000_206_000,
            kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                agent_initiated: false,
                error: None,
                origin: None,
                stop_reason: Some("end_turn".into()),
                origin_detail: None,
            }),
        },
        // Compaction notice between Turn 1 and Turn 2.
        CoordinatorChatItem {
            id: "notice-6".into(),
            seq: 6,
            updated_seq: 6,
            ts_ms: 1_795_000_300_000,
            kind: CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                notice_kind: CoordinatorChatNoticeKind::Compaction,
                text: "Context compacted".into(),
                pre_tokens: Some(150_000),
                post_tokens: Some(20_000),
                trigger: Some("auto".into()),
            }),
        },
        // Turn 2: post-compaction operator turn (selected product Alpha only).
        CoordinatorChatItem {
            id: "user-7".into(),
            seq: 7,
            updated_seq: 7,
            ts_ms: 1_795_000_400_000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text("Post-compaction check")
                    .client_message_id("cm-2")
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: "msg-8".into(),
            seq: 8,
            updated_seq: 8,
            ts_ms: 1_795_000_405_000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Coordinator)
                    .text("All green after compaction.")
                    .build(),
            ),
        },
    ];
    send_products.insert("cm-2".to_owned(), prod_a.id.clone());

    let session_meta = live_session_metadata(&state, &gen_id);
    let media_root = coordinator_chat_media_root(&state).expect("media root");
    archive_live_items_blocking(
        &state.work_db,
        state.conversation_redactor().as_ref(),
        &session_meta,
        Some(generation.dir()),
        Some(&media_root),
        &items,
        &send_products,
    )
    .unwrap();

    // Simulate GenerationStore pruning the raw generation directory completely.
    fs::remove_dir_all(generation.dir()).unwrap();
    assert!(!gen_img_path.exists());

    // Durable media directory exists with 0700 mode and holds the content-addressed image.
    let media_mode = fs::metadata(&media_root).unwrap().permissions().mode() & 0o777;
    assert_eq!(media_mode, 0o700, "durable media directory must be 0700");

    // Fetch full history through the RPC handler.
    let page = fetch_history_page(&state, None, None, 20).await;
    assert_eq!(page.session_dividers.len(), 1);
    let divider = &page.session_dividers[0];
    assert_eq!(divider.generation_id.as_deref(), Some(gen_id.as_str()));
    assert_eq!(divider.spawn_token.as_deref(), Some("tok-live-1"));
    assert_eq!(divider.start_reason.as_deref(), Some("recreate_operator_reset"));
    assert_eq!(divider.handoff_write_id.as_deref(), Some(handoff.write_id.as_str()));

    // Control prompts were omitted; secrets were scrubbed; image points to durable media.
    let all_json = serde_json::to_string(&page).unwrap();
    assert!(!all_json.contains("ctrl-auth"));
    assert!(!all_json.contains("ctrl-reset"));
    assert!(!all_json.contains(&auth_secret));
    assert!(!all_json.contains("github_pat_"));
    assert!(all_json.contains(REDACTED_PLACEHOLDER));

    let user_turn1 = page
        .items
        .iter()
        .find(|i| i.item.id == "user-3")
        .expect("turn 1 user item");
    assert_eq!(user_turn1.primary_product_id.as_deref(), Some(prod_b.id.as_str()));
    assert!(user_turn1.product_ids.contains(&prod_a.id));
    assert!(user_turn1.product_ids.contains(&prod_b.id));
    match &user_turn1.item.kind {
        CoordinatorChatItemKind::Message(msg) => {
            assert_eq!(msg.images.len(), 1);
            let durable_rel = &msg.images[0].path;
            assert!(
                durable_rel.starts_with(&format!("{COORDINATOR_CHAT_MEDIA_DIR_NAME}/"))
                    && durable_rel.ends_with(".png"),
                "unexpected durable media path: {durable_rel}"
            );
            let filename = durable_rel
                .strip_prefix(&format!("{COORDINATOR_CHAT_MEDIA_DIR_NAME}/"))
                .unwrap();
            let durable_file = media_root.join(filename);
            assert_eq!(fs::read(&durable_file).unwrap(), img_bytes);
            assert_eq!(fs::metadata(&durable_file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        other => panic!("expected message item, got {other:?}"),
    }

    // Turn 2's first item carries `compaction_before = true`.
    let post_compact = page
        .items
        .iter()
        .find(|i| i.item.id == "user-7")
        .expect("post-compaction item");
    assert!(post_compact.compaction_before);

    // Product filtering returns Turn 1 + Turn 2 for Alpha, and only Turn 1 for Beta.
    let beta_page = fetch_history_page(&state, None, Some(prod_b.id.clone()), 20).await;
    assert!(beta_page.items.iter().any(|i| i.item.id == "user-3"));
    assert!(!beta_page.items.iter().any(|i| i.item.id == "user-7"));

    // coordinator.handoff remains untouched as the model-facing rolling brief.
    match state.work_db.coordinator_handoff_state() {
        HandoffState::Present(stored) => {
            assert_eq!(stored.write_id, handoff.write_id);
            assert_eq!(stored.body, handoff.body);
        }
        other => panic!("expected untouched handoff, got {other:?}"),
    }

    // FTS5 search finds redacted text and never matches scrubbed secret.
    assert!(
        !state
            .work_db
            .search_coordinator_history_fts("compaction", 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        state
            .work_db
            .search_coordinator_history_fts(&format!("\"{auth_secret}\""), 10)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn live_archival_fails_closed_when_redactor_errors() {
    let (state, _dir) = test_server_state();
    state.set_conversation_redactor(Arc::new(AlwaysFailRedactor));
    let session_meta = live_session_metadata(&state, "gen-fail");
    let items = vec![CoordinatorChatItem {
        id: "user-1".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 1_795_000_500_000,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Operator)
                .text("sensitive prompt")
                .build(),
        ),
    }];

    let err = archive_live_items_blocking(
        &state.work_db,
        state.conversation_redactor().as_ref(),
        &session_meta,
        None,
        None,
        &items,
        &HashMap::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("fail-closed redaction"));

    let page = state.work_db.fetch_coordinator_history_page(None, None, 20).unwrap();
    assert!(page.items.is_empty());
}

fn write_wire_record(path: &std::path::Path, record: &WireRecord) {
    let mut file = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(file, "{}", serde_json::to_string(record).unwrap()).unwrap();
}

#[tokio::test]
async fn startup_import_backfills_generations_claude_and_codex_idempotently_and_paginates() {
    let (state, dir) = test_server_state();
    state
        .register_app_session("session-app".into(), make_session_sink())
        .await;

    let prod_mono = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Mono")
                .repo_remote_url("https://github.com/spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let prod_flunge = state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Flunge")
                .repo_remote_url("https://github.com/spinyfin/flunge.git")
                .build(),
        )
        .unwrap();
    let chore_mono = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(prod_mono.id.clone())
                .name("Wire history")
                .description("desc")
                .build(),
        )
        .unwrap();
    let mono_short = chore_mono.short_id.expect("mono short id");

    // 1. Surviving ACP generation on disk (intent.jsonl + wire.jsonl + image).
    let store_root = dir.path().join("coordinator-chat");
    let store = GenerationStore::new(&store_root);
    let generation = store.create().unwrap();
    fs::create_dir_all(generation.images_dir()).unwrap();
    let gen_img_bytes = b"\x89PNG\r\n\x1a\nsurviving-gen-image";
    fs::write(generation.images_dir().join("1-0.image"), gen_img_bytes).unwrap();
    fs::write(
        generation.intent_path(),
        [
            serde_json::json!({
                "seq": 1,
                "ts_ms": 1_795_000_029_000u64,
                "type": "queued",
                "intent_id": 1,
                "origin": "operator",
                "text": format!("Review {}/T{mono_short}", prod_mono.slug),
                "client_message_id": "cm-gen",
                "images": [{
                    "path": "images/1-0.image",
                    "mime_type": "image/png",
                    "filename": "gen-shot.png",
                    "byte_len": gen_img_bytes.len()
                }]
            })
            .to_string(),
            serde_json::json!({
                "seq": 2,
                "ts_ms": 1_795_000_029_500u64,
                "type": "sent",
                "intent_id": 1,
                "request_id": 1
            })
            .to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    write_wire_record(
        &generation.wire_path(),
        &WireRecord {
            seq: 1,
            ts_ms: 1_795_000_030_000,
            dir: Direction::ToAgent,
            line: serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/prompt",
                "params": {
                    "sessionId": "s-gen",
                    "prompt": [{"type": "text", "text": format!("Review {}/T{mono_short}", prod_mono.slug)}]
                }
            })
            .to_string(),
            invalid: None,
        },
    );
    write_wire_record(
        &generation.wire_path(),
        &WireRecord {
            seq: 2,
            ts_ms: 1_795_000_031_000,
            dir: Direction::FromAgent,
            line: serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s-gen",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Reviewed surviving generation."}
                    }
                }
            })
            .to_string(),
            invalid: None,
        },
    );
    write_wire_record(
        &generation.wire_path(),
        &WireRecord {
            seq: 3,
            ts_ms: 1_795_000_032_000,
            dir: Direction::FromAgent,
            line: serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"stopReason": "end_turn"}
            })
            .to_string(),
            invalid: None,
        },
    );

    // 2. Legacy Claude Code coordinator transcripts (one Mono-attributed + one unscoped).
    let claude_dir = dir.path().join("claude-projects");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("sess-mono.jsonl"),
        [
            serde_json::json!({
                "type": "user",
                "uuid": "c-u1",
                "timestamp": "2026-12-01T10:00:00.000Z",
                "message": {"content": format!("Check {}/T{mono_short} with api_key=\"leaked-claude-secret\"", prod_mono.slug)}
            })
            .to_string(),
            serde_json::json!({
                "type": "assistant",
                "uuid": "c-a1",
                "timestamp": "2026-12-01T10:00:05.000Z",
                "message": {"content": [{"type": "text", "text": "Checked Claude legacy turn."}]}
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .unwrap();
    fs::write(
        claude_dir.join("sess-unscoped.jsonl"),
        [
            serde_json::json!({
                "type": "user",
                "uuid": "c-u2",
                "timestamp": "2026-12-02T10:00:00.000Z",
                "message": {"content": "General unscoped question"}
            })
            .to_string(),
            serde_json::json!({
                "type": "assistant",
                "uuid": "c-a2",
                "timestamp": "2026-12-02T10:00:05.000Z",
                "message": {"content": [{"type": "text", "text": "General unscoped answer"}]}
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .unwrap();

    // 3. Codex rollout transcript matching coordinator cwd (Flunge repo mention) + unrelated cwd rollout.
    let coord_cwd = dir.path().join("coord-cwd");
    fs::create_dir_all(&coord_cwd).unwrap();
    let codex_home = dir.path().join("codex-home");
    let codex_sessions = codex_home.join("sessions/2026/12/03");
    fs::create_dir_all(&codex_sessions).unwrap();
    fs::write(
        codex_sessions.join("rollout-coord.jsonl"),
        [
            serde_json::json!({
                "timestamp": "2026-12-03T10:00:00.000Z",
                "type": "session_meta",
                "payload": {"session_id": "cx-1", "cwd": coord_cwd.to_string_lossy()}
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-12-03T10:00:01.000Z",
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "Audit spinyfin/flunge deployment"}
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-12-03T10:00:04.000Z",
                "type": "response_item",
                "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Audited Flunge rollout."}]}
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-12-03T10:00:05.000Z",
                "type": "event_msg",
                "payload": {"type": "task_complete"}
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .unwrap();
    fs::write(
        codex_sessions.join("rollout-unrelated.jsonl"),
        [
            serde_json::json!({
                "timestamp": "2026-12-03T11:00:00.000Z",
                "type": "session_meta",
                "payload": {"session_id": "cx-other", "cwd": "/tmp/not-the-coordinator"}
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-12-03T11:00:01.000Z",
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "Must not be imported"}
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .unwrap();

    state.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .generation_store_root_override(store_root)
            .build(),
    ));
    state
        .coordinator
        .chat
        .lock()
        .unwrap()
        .main_mut()
        .test_history_import_override = Some(HistoryImportSourceOverrides {
        claude_projects_dir: Some(claude_dir),
        codex_homes: vec![(codex_home, Some(coord_cwd))],
    });

    // First import pass persists all 4 coordinator sessions (1 generation + 2 Claude + 1 Codex).
    let first = run_startup_history_import(&state, true).await.unwrap();
    assert_eq!(first.sessions_imported, 4);
    assert_eq!(first.skipped_errors, 0);
    assert!(first.items_written >= 8);

    // Second import pass is completely idempotent.
    let second = run_startup_history_import(&state, true).await.unwrap();
    assert_eq!(second.sessions_imported, 0);
    assert_eq!(second.items_written, 0);
    assert_eq!(second.skipped_errors, 0);

    // Walk full timeline via cursor pagination with page size 2.
    let mut collected = Vec::new();
    let mut seen_uids = std::collections::HashSet::new();
    let mut cursor = None;
    loop {
        let page = fetch_history_page(&state, cursor, None, 2).await;
        for item in &page.items {
            assert!(
                seen_uids.insert(item.item_uid.clone()),
                "duplicate item_uid across pages: {}",
                item.item_uid
            );
        }
        let next = page.next_cursor.clone();
        collected.splice(0..0, page.items);
        if next.is_none() {
            break;
        }
        cursor = next;
    }

    let rendered = serde_json::to_string(&collected).unwrap();
    assert!(!rendered.contains("leaked-claude-secret"));
    assert!(!rendered.contains("Must not be imported"));
    assert!(rendered.contains("Checked Claude legacy turn."));
    assert!(rendered.contains("General unscoped answer"));
    assert!(rendered.contains("Audited Flunge rollout."));
    assert!(rendered.contains("Reviewed surviving generation."));

    // Product-scoped queries return only turns attributed to that product and
    // exclude unscoped historical turns.
    let mono_page = fetch_history_page(&state, None, Some(prod_mono.id.clone()), 50).await;
    let mono_json = serde_json::to_string(&mono_page).unwrap();
    assert!(mono_json.contains("Checked Claude legacy turn."));
    assert!(mono_json.contains("Reviewed surviving generation."));
    assert!(!mono_json.contains("General unscoped answer"));
    assert!(!mono_json.contains("Audited Flunge rollout."));

    let flunge_page = fetch_history_page(&state, None, Some(prod_flunge.id.clone()), 50).await;
    let flunge_json = serde_json::to_string(&flunge_page).unwrap();
    assert!(flunge_json.contains("Audited Flunge rollout."));
    assert!(!flunge_json.contains("Checked Claude legacy turn."));
    assert!(!flunge_json.contains("General unscoped answer"));
}

fn history_message(id: &str, seq: u64, text: &str) -> CoordinatorChatItem {
    CoordinatorChatItem {
        id: id.into(),
        seq,
        updated_seq: seq,
        ts_ms: seq * 1000,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Coordinator)
                .text(text)
                .build(),
        ),
    }
}

#[tokio::test]
async fn generation_identity_suppresses_matching_claude_transcript_after_pruning() {
    use crate::app::coordinator_history::{HistoryImportSources, import_sources_blocking};
    let (state, dir) = test_server_state();
    let root = dir.path().join("generations");
    let store = GenerationStore::new(&root);
    let generation = store.create().unwrap();
    for (seq, direction, line) in [
        (
            1,
            Direction::ToAgent,
            serde_json::json!({"id":0,"jsonrpc":"2.0","method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
        ),
        (
            2,
            Direction::FromAgent,
            serde_json::json!({"id":0,"jsonrpc":"2.0","result":{"sessionId":"claude-acp-session"}}),
        ),
        (
            3,
            Direction::FromAgent,
            serde_json::json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"claude-acp-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Journal reply"}}}}),
        ),
    ] {
        write_wire_record(
            &generation.wire_path(),
            &WireRecord {
                seq,
                ts_ms: seq * 1000,
                dir: direction,
                line: line.to_string(),
                invalid: None,
            },
        );
    }
    let claude = dir.path().join("transcripts");
    fs::create_dir_all(&claude).unwrap();
    fs::write(
        claude.join("different-name.jsonl"),
        serde_json::json!({
            "type":"assistant", "uuid":"first", "sessionId":"claude-acp-session",
            "message":{"content":[{"type":"text","text":"Duplicate reply"}]}
        })
        .to_string(),
    )
    .unwrap();
    let expired = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
    for path in [generation.wire_path(), generation.dir().to_path_buf()] {
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(expired))
            .unwrap();
    }
    let redactor = state.conversation_redactor();
    let import = || {
        import_sources_blocking(
            &state.work_db,
            redactor.as_ref(),
            HistoryImportSources {
                generation_store_root: Some(&root),
                claude_dir: Some(&claude),
                ..Default::default()
            },
            None,
            &|| true,
        )
        .unwrap()
    };
    let live = import_sources_blocking(
        &state.work_db,
        redactor.as_ref(),
        HistoryImportSources {
            generation_store_root: Some(&root),
            skip_live_generation_id: Some(generation.id()),
            claude_dir: Some(&claude),
            ..Default::default()
        },
        None,
        &|| true,
    )
    .unwrap();
    assert_eq!(live.sessions_imported, 1);
    assert_eq!(live.items_written, 0);
    let report = import();
    assert_eq!(report.sessions_imported, 0);
    assert_eq!(
        state.work_db.coordinator_history_provider_session_ids().unwrap(),
        vec!["claude-acp-session"]
    );
    let page = state.work_db.fetch_coordinator_history_page(None, None, 50).unwrap();
    assert_eq!(page.session_dividers.len(), 1);
    assert!(!serde_json::to_string(&page).unwrap().contains("Duplicate reply"));

    // Starting a replacement with an expired journal must not lose the archived
    // conversation or the identity used to reject subsequent transcript copies.
    let unarchived = store.create().unwrap();
    fs::write(
        unarchived.wire_path(),
        fs::read_to_string(generation.wire_path())
            .unwrap()
            .replace("claude-acp-session", "expired-unarchived"),
    )
    .unwrap();
    for path in [unarchived.wire_path(), unarchived.dir().to_path_buf()] {
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(expired))
            .unwrap();
    }
    state.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .generation_store_root_override(root.clone())
            .build(),
    ));
    state
        .coordinator
        .chat
        .lock()
        .unwrap()
        .main_mut()
        .test_history_import_override = Some(HistoryImportSourceOverrides {
        claude_projects_dir: Some(claude.clone()),
        codex_homes: Vec::new(),
    });
    // The ordering this flag restores: creation waits for the whole import.
    state
        .feature_flags
        .set(
            boss_feature_flags::COORDINATOR_LAUNCH_AHEAD_OF_HISTORY_IMPORT_FLAG,
            false,
        )
        .unwrap();
    let backfill = crate::app::coordinator_history::spawn_startup_history_import(state.clone(), true).await;
    // Adoption remains available, but retention cannot delete the unarchived
    // generation. Exercise the same barrier passed to chat launch.
    assert!(state.coordinator.tmux_lock.try_lock().is_ok());
    assert!(state.coordinator.history_import_lock.try_lock().is_err());
    let replacement_state = state.clone();
    let replacement_root = root.clone();
    let replacement = tokio::spawn(async move {
        let lifecycle = replacement_state.coordinator.tmux_lock.lock().await;
        let ctx = replacement_state.coordinator_chat_launch_context(&lifecycle);
        boss_engine_runtime::coordinator_tmux::chat_backend::create_generation_after_history_import(
            replacement_root,
            ctx.history_import_barrier.as_ref(),
            ctx.launch_ahead_of_history_import,
        )
        .await
        .unwrap()
    });
    backfill.await.unwrap();
    replacement.await.unwrap();
    assert!(
        state
            .work_db
            .fetch_coordinator_history_page(None, None, 50)
            .unwrap()
            .session_dividers
            .iter()
            .any(|session| session.generation_id.as_deref() == Some(unarchived.id()))
    );
    assert!(!generation.dir().exists());
    assert!(!unarchived.dir().exists());
    fs::rename(
        claude.join("different-name.jsonl"),
        claude.join("claude-acp-session.jsonl"),
    )
    .unwrap();
    fs::write(
        claude.join("claude-acp-session.jsonl"),
        serde_json::json!({
            "type":"assistant", "uuid":"second", "message":{"content":[{"type":"text","text":"Duplicate reply"}]}
        })
        .to_string(),
    )
    .unwrap();
    let report = import();
    assert_eq!(report.sessions_imported, 0);
    assert_eq!(
        state
            .work_db
            .fetch_coordinator_history_page(None, None, 50)
            .unwrap()
            .session_dividers
            .len(),
        2
    );
}

#[test]
fn disabling_history_mid_import_stops_subsequent_files_and_writes() {
    use crate::app::coordinator_history::{HistoryImportSources, import_sources_blocking};
    struct StopRedactor {
        state: TestServer,
    }
    impl ConversationRedactor for StopRedactor {
        fn redact_message(&self, text: &str, _: &CredentialRedactor) -> Result<Option<String>, RedactionError> {
            assert_ne!(text, "last", "a disabled import must not parse the next file");
            if text == "stop import" {
                self.state
                    .feature_flags
                    .set(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG, false)
                    .unwrap();
                return Ok(None);
            }
            Ok(Some(text.into()))
        }
    }
    let (state, dir) = test_server_state();
    for (name, text) in [("a.jsonl", "first"), ("b.jsonl", "stop import"), ("c.jsonl", "last")] {
        fs::write(
            dir.path().join(name),
            serde_json::json!({
                "type":"user","uuid":name,"message":{"content":text}
            })
            .to_string(),
        )
        .unwrap();
    }
    let report = import_sources_blocking(
        &state.work_db,
        &StopRedactor { state: state.clone() },
        HistoryImportSources {
            claude_dir: Some(dir.path()),
            ..Default::default()
        },
        None,
        &|| {
            state
                .feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
        },
    )
    .unwrap();
    assert_eq!(report.sessions_imported, 1);
    let page = state.work_db.fetch_coordinator_history_page(None, None, 50).unwrap();
    let json = serde_json::to_string(&page).unwrap();
    assert!(json.contains("first"));
    assert!(!json.contains("stop import"));
    assert!(!json.contains("last"));
}

#[tokio::test]
async fn clearing_chat_during_import_holds_lifecycle_until_final_archive_drains() {
    use crate::app::coordinator_history::live_history_archiver;
    let (state, _dir) = test_server_state();
    let history = state.coordinator.history_import_lock.lock().await;
    let (mut archive, worker) = live_history_archiver(&state, "cleared-generation");
    archive.upsert_item(history_message("reply", 2, "final reply before clear"));
    drop(archive);
    state.coordinator.chat.lock().unwrap().main_mut().history_worker = Some(worker);
    let lifecycle = state.coordinator.tmux_lock.lock().await;
    let mut clear = Box::pin(state.clear_coordinator_chat_service());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), &mut clear)
            .await
            .is_err(),
        "clearing must preserve the final archive while startup import is held"
    );
    assert!(state.coordinator.tmux_lock.try_lock().is_err());
    drop(history);
    tokio::time::timeout(std::time::Duration::from_secs(5), clear)
        .await
        .unwrap();
    drop(lifecycle);
    assert!(state.coordinator.tmux_lock.try_lock().is_ok());
    let page = state.work_db.fetch_coordinator_history_page(None, None, 50).unwrap();
    assert!(
        serde_json::to_string(&page)
            .unwrap()
            .contains("final reply before clear")
    );
}

#[tokio::test]
async fn live_archive_waits_for_import_then_drains_the_latest_snapshot() {
    use crate::app::coordinator_history::live_history_archiver;
    let (state, _dir) = test_server_state();
    let history = state.coordinator.history_import_lock.lock().await;
    let generation_id = "surviving-chat-generation";
    let metadata = live_session_metadata(&state, generation_id);
    let (mut archive, mut worker) = live_history_archiver(&state, generation_id);
    archive.upsert_item(history_message("reply", 2, "fresh live reply"));
    drop(archive);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), &mut worker)
            .await
            .is_err(),
        "live archival must not race a stale startup snapshot"
    );
    assert!(
        state
            .work_db
            .fetch_coordinator_history_page(None, None, 50)
            .unwrap()
            .items
            .is_empty()
    );
    archive_live_items_blocking(
        &state.work_db,
        state.conversation_redactor().as_ref(),
        &metadata,
        None,
        None,
        &[history_message("reply", 2, "old imported reply")],
        &HashMap::new(),
    )
    .unwrap();
    drop(history);
    tokio::time::timeout(std::time::Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    let page = state.work_db.fetch_coordinator_history_page(None, None, 50).unwrap();
    let rendered = serde_json::to_string(&page).unwrap();
    assert!(rendered.contains("fresh live reply"));
    assert!(!rendered.contains("old imported reply"));
}

#[tokio::test]
async fn archive_queue_coalesces_and_drains_without_waiting_on_a_blocked_redactor() {
    use crate::app::coordinator_history::live_history_archiver;
    struct BlockingRedactor {
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }
    impl ConversationRedactor for BlockingRedactor {
        fn redact_message(&self, text: &str, _: &CredentialRedactor) -> Result<Option<String>, RedactionError> {
            if let Some(started) = self.started.lock().unwrap().take() {
                let _ = started.send(());
                let (lock, wake) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = wake.wait(released).unwrap();
                }
            }
            Ok(Some(text.into()))
        }
    }
    let (state, _dir) = test_server_state();
    let (started, wait) = tokio::sync::oneshot::channel();
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    struct ReleaseOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }
    let _release_on_drop = ReleaseOnDrop(release.clone());
    state.set_conversation_redactor(Arc::new(BlockingRedactor {
        started: std::sync::Mutex::new(Some(started)),
        release: release.clone(),
    }));
    let host_dir = tempfile::Builder::new().prefix("hist").tempdir().unwrap();
    let generation = GenerationStore::new(host_dir.path().join("chat")).create().unwrap();
    let host = boss_engine_coordinator_chat_mock_host::MockHost::start(
        host_dir.path(),
        generation.wire_path(),
        Vec::new(),
        false,
    );
    let service = boss_engine_coordinator_chat::ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
        endpoint: boss_engine_coordinator_chat::HostEndpoint {
            socket_path: host.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        },
        generation,
        redactor: CredentialRedactor::none(),
        tuning: Default::default(),
    })
    .await
    .unwrap();
    let sink = make_session_sink();
    state.register_app_session("session-app".into(), sink.clone()).await;
    state.topic_broker.register_session("session-app", sink.clone()).await;
    crate::app::subscriptions::handle_subscribe(
        dispatch(&state, &sink, "session-app"),
        FrontendRequest::Subscribe {
            topics: vec![boss_protocol::TOPIC_COORDINATOR_CHAT.to_owned()],
        },
    )
    .await;
    sink.next().await.unwrap();
    let (mut archive, worker) = live_history_archiver(&state, service.generation_id());
    archive.upsert_item(history_message("reply", 2, "initial"));
    wait.await.unwrap();
    let (pushes, receiver) = tokio::sync::broadcast::channel(16);
    let forwarder = tokio::spawn(crate::app::coordinator_chat::forward_chat_service_events(
        state.clone(),
        service.clone(),
        receiver,
        archive,
    ));
    // The initial state is forwarded even though archival is blocked.
    tokio::time::timeout(std::time::Duration::from_secs(5), sink.next())
        .await
        .unwrap()
        .unwrap();
    for item in [
        history_message("reply", 2, "latest"),
        CoordinatorChatItem {
            id: "prompt-2".into(),
            seq: 2,
            updated_seq: 2,
            ts_ms: 1000,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text("question")
                    .build(),
            ),
        },
    ] {
        pushes
            .send(boss_engine_coordinator_chat::ChatPush {
                generation: service.generation_id().into(),
                update: boss_protocol::CoordinatorChatTopicUpdate::Item { item },
            })
            .unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), sink.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            event.payload,
            FrontendEvent::TopicEvent {
                event: TopicEventPayload::CoordinatorChat {
                    update: boss_protocol::CoordinatorChatTopicUpdate::Item { .. },
                    ..
                },
                ..
            }
        ));
    }
    drop(pushes);
    forwarder.await.unwrap();
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    worker.await.unwrap();
    service.shutdown().await;
    let page = state.work_db.fetch_coordinator_history_page(None, None, 50).unwrap();
    let rendered = serde_json::to_string(&page).unwrap();
    assert!(rendered.contains("latest"));
    assert!(!rendered.contains("initial"));
    assert_eq!(page.items[0].item.id, "prompt-2");
    assert!(page.session_dividers[0].ended_at_ms.is_some());
}
