//! Tier-2 Trigger-3 promotion: sustained pre-project/cross-project technical
//! effort classification, threshold enforcement, and engine_backfill tags.
use super::super::coordinator_thread_followup::{PendingTurn, Work, run};
use super::*;
use boss_engine_utility_model::{CallMeter, UtilityCall, UtilityModel, UtilityModelError, UtilityTask};
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorThreadCreationTrigger as Trigger, CreateProductInput,
};
use boss_work_db::{CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput};
use serde_json::json;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BASE_MS: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;

struct Loopback {
    endpoint: String,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl Loopback {
    fn calls(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return String::new();
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                return String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
            }
        }
    }
}

async fn loopback(reply: impl Fn(usize, &str) -> String + Send + Sync + 'static) -> Loopback {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let reply = Arc::new(reply);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (seen, reply) = (seen.clone(), reply.clone());
            tokio::spawn(async move {
                let body = read_request(&mut stream).await;
                let call = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(body.clone());
                    seen.len()
                };
                let payload = json!({"content":[{"type":"text","text":reply(call, &body)}]}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Loopback { endpoint, bodies }
}

#[derive(Debug)]
struct LoopbackModel {
    endpoint: String,
}

impl UtilityModel for LoopbackModel {
    fn provider_id(&self) -> &str {
        "loopback"
    }

    fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        Ok(UtilityCall {
            provider: "loopback".to_owned(),
            endpoint: self.endpoint.clone(),
            model: task.default_model().to_owned(),
            api_key: "loopback-key".to_owned(),
            meter: CallMeter::unmetered(task),
        })
    }
}

fn state_for(server: &Loopback) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        utility_model: Some(Arc::new(LoopbackModel {
            endpoint: server.endpoint.clone(),
        })),
        ..Default::default()
    })
}

fn product(state: &ServerState) -> String {
    state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Ongoing")
                .repo_remote_url("https://github.com/example/repository")
                .build(),
        )
        .unwrap()
        .id
}

fn seed_turn(
    state: &ServerState,
    session: &str,
    seq: i64,
    product: &str,
    started_at: i64,
    owner: &str,
    refs: &[String],
) {
    let turn_uid = format!("{session}:turn:{seq}");
    let message = |role, text: &str, suffix: &str, item_seq: i64| {
        let item = CoordinatorChatItem {
            id: format!("{turn_uid}:{suffix}"),
            seq: item_seq as u64,
            updated_seq: item_seq as u64,
            ts_ms: started_at as u64 + item_seq as u64,
            kind: CoordinatorChatItemKind::Message(CoordinatorChatMessageItem::builder().role(role).text(text).build()),
        };
        CoordinatorHistoryItemInput::builder()
            .item_uid(format!("{turn_uid}:{suffix}"))
            .item_id(item.id.clone())
            .item_seq(item_seq)
            .created_at_ms(started_at + item_seq)
            .item_kind("message")
            .item_json(serde_json::to_string(&item).unwrap())
            .searchable_text(text)
            .build()
    };
    let items = vec![
        message(CoordinatorChatMessageRole::Operator, owner, "owner", 1),
        message(CoordinatorChatMessageRole::Coordinator, "Investigating.", "reply", 2),
    ];
    state
        .work_db
        .persist_coordinator_history_session(
            &CoordinatorHistorySessionInput::builder()
                .session_id(session)
                .source_key(session)
                .source_kind("chat_generation")
                .generation_id(session)
                .driver("claude")
                .started_at_ms(BASE_MS)
                .build(),
            &[CoordinatorHistoryTurnInput::builder()
                .turn_uid(&turn_uid)
                .turn_seq(seq)
                .primary_product_id(product)
                .product_ids(vec![product.to_owned()])
                .product_source("selected_product")
                .referenced_entities(refs.to_vec())
                .owner_excerpt(owner)
                .reply_excerpt("Investigating.")
                .started_at_ms(started_at)
                .ended_at_ms(started_at + 1_000)
                .items(items)
                .build()],
        )
        .unwrap();
}

fn pending(turn_uid: &str, product: &str, owner: &str, started_at: i64) -> PendingTurn {
    PendingTurn::builder()
        .turn_uid(turn_uid)
        .product_id(product)
        .product_source("selected_product")
        .owner(owner)
        .reply("Investigating.")
        .started_at_ms(started_at)
        .build()
}

fn thread_tag_sources(state: &ServerState, thread_id: &str) -> Vec<String> {
    let mut sources: Vec<String> = state
        .work_db
        .connect()
        .unwrap()
        .prepare("SELECT DISTINCT tag_source FROM coordinator_thread_items WHERE thread_id=?1")
        .unwrap()
        .query_map([thread_id], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    sources.sort();
    sources
}

#[tokio::test]
async fn semantic_ongoing_effort_promotes_and_backfills_selected_turns() {
    let server = loopback(|_, _| {
        json!({
            "action": "promote_ongoing_effort",
            "confidence": 0.9,
            "prior_turn_uids": ["s1:turn:1", "s1:turn:2"],
            "new_thread": {"title": "CAS corruption investigation", "status_line": "Tracing cache failures"}
        })
        .to_string()
    })
    .await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    seed_turn(&state, "s1", 1, &product, BASE_MS, "Investigate CAS corruption", &[]);
    seed_turn(
        &state,
        "s1",
        2,
        &product,
        BASE_MS + 31 * MINUTE,
        "More on the CAS failure",
        &[],
    );
    seed_turn(
        &state,
        "s2",
        3,
        &product,
        BASE_MS + 32 * MINUTE,
        "Still tracing it",
        &[],
    );
    let unrelated = "s2:turn:4";
    seed_turn(
        &state,
        "s2",
        4,
        &product,
        BASE_MS + 33 * MINUTE,
        "Unrelated build farm question",
        &[],
    );

    run(
        &state,
        Work::from_turns(vec![pending(
            "s2:turn:3",
            &product,
            "Still tracing it",
            BASE_MS + 32 * MINUTE,
        )]),
    )
    .await;

    let threads = state
        .work_db
        .list_coordinator_threads(Some(&product), true, None, 10)
        .unwrap();
    assert_eq!(threads.len(), 1, "{threads:?}");
    let thread = &threads[0];
    assert_eq!(thread.creation_trigger, Trigger::OngoingEffort);
    assert_eq!(thread.title, "CAS corruption investigation");
    assert_eq!(thread.created_at, BASE_MS);
    assert_eq!(thread.primary_project_id, None);
    assert_eq!(
        thread_tag_sources(&state, &thread.id),
        ["engine_backfill", "utility_ongoing_effort"]
    );
    for turn in ["s1:turn:1", "s1:turn:2", "s2:turn:3"] {
        let tagged = state.work_db.coordinator_turn_threads(turn).unwrap();
        assert_eq!(tagged.len(), 1, "{turn}");
        assert_eq!(tagged[0].id, thread.id);
    }
    assert!(state.work_db.coordinator_turn_threads(unrelated).unwrap().is_empty());
    assert_eq!(server.calls(), 1);
}

#[tokio::test]
async fn semantic_promotion_rejects_short_span_and_low_confidence() {
    for (confidence, seq2_at) in [(0.9, BASE_MS + 2 * MINUTE), (0.79, BASE_MS + 31 * MINUTE)] {
        let reply = json!({
            "action": "promote_ongoing_effort",
            "confidence": confidence,
            "prior_turn_uids": ["s1:turn:1", "s1:turn:2"],
            "new_thread": {"title": "CAS corruption investigation", "status_line": "Tracing"}
        })
        .to_string();
        let server = loopback(move |_, _| reply.clone()).await;
        let (state, _dir) = state_for(&server);
        let product = product(&state);
        seed_turn(&state, "s1", 1, &product, BASE_MS, "Investigate CAS corruption", &[]);
        seed_turn(&state, "s1", 2, &product, seq2_at, "More on CAS", &[]);
        seed_turn(&state, "s1", 3, &product, seq2_at + MINUTE, "Still tracing", &[]);

        run(
            &state,
            Work::from_turns(vec![pending("s1:turn:3", &product, "Still tracing", seq2_at + MINUTE)]),
        )
        .await;

        assert!(
            state
                .work_db
                .list_coordinator_threads(Some(&product), true, None, 10)
                .unwrap()
                .is_empty(),
            "confidence={confidence} span={seq2_at}"
        );
    }
}
