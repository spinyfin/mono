//! Socket-level tests for perpetual coordinator history and live archival.

use super::*;
use crate::app::coordinator_chat::handle_coordinator_chat;
use boss_engine_coordinator_chat::history_import;
use boss_engine_coordinator_chat::{
    ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
};
use boss_protocol::{
    CoordinatorChatHistoryPage, CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem,
    CoordinatorChatMessageRole, CoordinatorChatNoticeKind, CoordinatorChatOperation, CoordinatorChatOutcome,
    CoordinatorChatTurnBoundaryItem, CoordinatorChatTurnOrigin,
};
use boss_work_db::coordinator_history::{
    CoordinatorHistoryItemRecord, CoordinatorHistorySessionRecord, CoordinatorHistoryTurnRecord,
};

fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, session_id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id(session_id)
        .request_id("req-history")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

fn seed_session(db: &WorkDb, session_id: &str, started_at_ms: i64) {
    db.upsert_coordinator_history_session(
        &CoordinatorHistorySessionRecord::builder()
            .session_id(session_id)
            .source_kind("chat_generation")
            .driver("claude")
            .source_key(format!("gen:{session_id}"))
            .started_at_ms(started_at_ms)
            .maybe_generation_id(Some(session_id.trim_start_matches("gen:").to_owned()))
            .build(),
    )
    .unwrap();
}

fn seed_turn(db: &WorkDb, session_id: &str, turn_seq: i64, started_at_ms: i64, product: Option<&str>) {
    let turn_uid = format!("{session_id}:turn:{turn_seq}");
    db.upsert_coordinator_history_turn(
        &CoordinatorHistoryTurnRecord::builder()
            .turn_uid(turn_uid.clone())
            .session_id(session_id)
            .turn_seq(turn_seq)
            .product_source(if product.is_some() {
                "selected_product"
            } else {
                "unscoped"
            })
            .maybe_primary_product_id(product.map(str::to_owned))
            .started_at_ms(started_at_ms)
            .ended_at_ms(started_at_ms + 10)
            .build(),
    )
    .unwrap();
    if let Some(product_id) = product {
        db.replace_coordinator_history_turn_products(&turn_uid, &[product_id.to_owned()])
            .unwrap();
    }
}

fn seed_message(db: &WorkDb, session_id: &str, turn_seq: i64, item_id: &str, seq: i64, ts_ms: i64, text: &str) {
    let item = CoordinatorChatItem {
        id: item_id.to_owned(),
        seq: seq as u64,
        updated_seq: seq as u64,
        ts_ms: ts_ms as u64,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Coordinator)
                .text(text)
                .build(),
        ),
    };
    db.upsert_coordinator_history_item(
        &CoordinatorHistoryItemRecord::builder()
            .item_uid(format!("{session_id}:{item_id}"))
            .session_id(session_id)
            .turn_uid(format!("{session_id}:turn:{turn_seq}"))
            .item_id(item_id)
            .item_seq(seq)
            .created_at_ms(ts_ms)
            .item_kind("message")
            .item_json(serde_json::to_string(&item).unwrap())
            .searchable_text(text)
            .build(),
    )
    .unwrap();
}

async fn fetch_history(
    state: &Arc<ServerState>,
    before_cursor: Option<String>,
    product_id: Option<String>,
    limit: u32,
) -> CoordinatorChatHistoryPage {
    let sink = make_session_sink();
    handle_coordinator_chat(
        dispatch(state, &sink, "session-app"),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::FetchHistory {
                before_cursor,
                product_id,
                limit,
            },
        },
    )
    .await;
    match sink.next().await.expect("history response").payload {
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::History(page),
        } => *page,
        other => panic!("expected history outcome, got {other:?}"),
    }
}

#[tokio::test]
async fn fetch_history_pages_across_sessions_and_filters_by_product_without_live_backend() {
    let (state, _dir) = test_server_state();
    state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    let db = state.work_db.clone();
    seed_session(&db, "gen:g1", 1_000);
    seed_session(&db, "claude:old", 2_000);
    seed_turn(&db, "gen:g1", 0, 1_000, Some("prod-a"));
    seed_turn(&db, "claude:old", 0, 2_000, Some("prod-b"));
    seed_turn(&db, "claude:old", 1, 3_000, Some("prod-a"));
    seed_message(&db, "gen:g1", 0, "msg-1", 1, 1_000, "old");
    seed_message(&db, "claude:old", 0, "msg-2", 1, 2_000, "other product");
    seed_message(&db, "claude:old", 1, "msg-3", 2, 3_000, "new");

    let first = fetch_history(&state, None, None, 2).await;
    assert_eq!(
        first.items.iter().map(|item| item.item.id.as_str()).collect::<Vec<_>>(),
        vec!["msg-2", "msg-3"]
    );
    assert_eq!(first.session_dividers.len(), 1);
    assert_eq!(first.session_dividers[0].session_id, "claude:old");
    assert!(first.next_cursor.is_some());

    let second = fetch_history(&state, first.next_cursor.clone(), None, 2).await;
    assert_eq!(
        second
            .items
            .iter()
            .map(|item| item.item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["msg-1"]
    );
    assert!(second.next_cursor.is_none());

    let product_a = fetch_history(&state, None, Some("prod-a".to_owned()), 50).await;
    assert_eq!(
        product_a
            .items
            .iter()
            .map(|item| item.item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["msg-1", "msg-3"]
    );
    assert_eq!(product_a.session_dividers.len(), 2);
}

#[tokio::test]
async fn fetch_history_is_empty_when_the_kill_switch_is_off() {
    let (state, _dir) = test_server_state();
    state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    seed_session(&state.work_db, "gen:g1", 1_000);
    seed_turn(&state.work_db, "gen:g1", 0, 1_000, None);
    seed_message(&state.work_db, "gen:g1", 0, "msg-1", 1, 1_000, "hidden from history");
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG, false)
        .unwrap();

    let page = fetch_history(&state, None, None, 50).await;
    assert!(page.items.is_empty());
    assert!(page.session_dividers.is_empty());
    assert!(page.next_cursor.is_none());
}

#[tokio::test]
async fn live_archival_persists_redacted_items_and_send_time_product_attribution() {
    let (state, dir) = test_server_state();
    let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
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
    service
        .append_notice(CoordinatorChatNoticeKind::Info, "history notice")
        .await
        .unwrap();
    state.archive_live_coordinator_history(&service).await.unwrap();

    state.note_coordinator_chat_send("client-1", Some("prod-selected".to_owned()));
    let item = CoordinatorChatItem {
        id: "user-1".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 1_795_000_000_000,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Operator)
                .text("ship it")
                .client_message_id("client-1")
                .build(),
        ),
    };
    let mut items = vec![item.clone()];
    items.push(CoordinatorChatItem {
        id: "turn-2".into(),
        seq: 2,
        updated_seq: 2,
        ts_ms: 1_795_000_000_010,
        kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
            agent_initiated: false,
            error: None,
            origin: Some(CoordinatorChatTurnOrigin::Human),
            stop_reason: Some("end_turn".to_owned()),
            origin_detail: None,
        }),
    });
    let turns = history_import::archive_turn_spans("gen:live", &items, &CredentialRedactor::none());
    seed_session(&state.work_db, "gen:live", 1_795_000_000_000);
    state.persist_turns("gen:live", &turns).unwrap();

    let page = state
        .work_db
        .coordinator_history_page(&boss_work_db::coordinator_history::CoordinatorHistoryPageQuery {
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert!(
        page.items.iter().any(|row| row.item_json.contains("history notice")),
        "append_notice item must be archived"
    );

    let conn = state.work_db.connect().unwrap();
    let product_ids: Vec<String> = conn
        .prepare("SELECT product_id FROM coordinator_history_turn_products WHERE turn_uid = 'gen:live:turn:0'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(product_ids, vec!["prod-selected".to_owned()]);
    let source: String = conn
        .query_row(
            "SELECT product_source FROM coordinator_history_turns WHERE turn_uid = 'gen:live:turn:0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(source, "selected_product");
}

#[test]
fn redaction_drops_control_prompts_before_persistence() {
    let control = CoordinatorChatItem {
        id: "user-1".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 1,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Engine)
                .text("[Boss handoff authorization id=abc] secret")
                .hidden_from_chat(true)
                .build(),
        ),
    };
    assert!(
        history_import::redact_history_item(&control, &CredentialRedactor::none())
            .unwrap()
            .is_none()
    );
}

#[test]
fn imported_sessions_are_idempotent_by_source_key() {
    let (state, _dir) = test_server_state();
    let item = history_import::ImportedItem {
        item_uid: "claude:s1:msg-1".to_owned(),
        item_id: "msg-1".to_owned(),
        item_seq: 1,
        created_at_ms: 1_000,
        item_kind: "message".to_owned(),
        item_json: "{\"id\":\"msg-1\",\"seq\":1,\"updated_seq\":1,\"ts_ms\":1000,\"kind\":{\"type\":\"message\",\"role\":\"coordinator\",\"text\":\"hi\"}}".to_owned(),
        searchable_text: "hi".to_owned(),
        client_message_id: None,
    };
    let session = history_import::ImportedSession {
        session_id: "claude:s1".to_owned(),
        source_kind: history_import::SOURCE_KIND_CLAUDE_TRANSCRIPT.to_owned(),
        generation_id: None,
        driver: "claude".to_owned(),
        spawn_token: None,
        start_reason: None,
        handoff_write_id: None,
        source_key: "claude:/tmp/session.jsonl:u1".to_owned(),
        started_at_ms: 1_000,
        ended_at_ms: Some(1_000),
        turns: vec![history_import::ImportedTurn {
            turn_uid: "claude:s1:turn:0".to_owned(),
            turn_seq: 0,
            compaction_before: false,
            owner_excerpt: "hi".to_owned(),
            reply_excerpt: "hi".to_owned(),
            started_at_ms: 1_000,
            ended_at_ms: 1_000,
            reference_candidates: Vec::new(),
            items: vec![item],
        }],
        cwd: None,
    };
    state.persist_imported_session(session.clone(), None).unwrap();
    state.persist_imported_session(session, None).unwrap();

    let conn = state.work_db.connect().unwrap();
    let sessions: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM coordinator_history_sessions WHERE source_key = 'claude:/tmp/session.jsonl:u1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sessions, 1);
    let items: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM coordinator_history_items WHERE item_uid = 'claude:s1:msg-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(items, 1);
}
