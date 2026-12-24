//! Detached follow-up classification and seed-title polish, against a loopback
//! model endpoint so the real prompt, transport and reply handling run.
use super::super::coordinator_thread_followup::{PendingTurn, Tracker, Work, run};
use super::super::coordinator_threads;
use super::*;
use boss_engine_coordinator_chat::{AttributionSnapshot, ImportedHistoryItem, ImportedHistoryTurn, TurnKind, TurnSpan};
use boss_engine_utility_model::{CallMeter, UtilityCall, UtilityModel, UtilityModelError, UtilityTask};
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorThreadCreationTrigger as Trigger, CoordinatorThreadLinkKind, CoordinatorThreadStatus,
    CoordinatorThreadSummary, CreateChoreInput, CreateProductInput,
};
use boss_work_db::WorkDbTestCreators;
use boss_work_db::{CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput};
use serde_json::json;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod expiry;
mod grouping;
mod per_request;

const BASE_MS: i64 = 1_800_000_000_000;

/// Serves Anthropic-shaped message replies on loopback and records each request
/// body. `reply` receives the 1-based call number and the request body.
struct Loopback {
    endpoint: String,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl Loopback {
    fn calls(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }

    fn prompt(&self, call: usize) -> String {
        let body: serde_json::Value = serde_json::from_str(&self.bodies.lock().unwrap()[call]).unwrap();
        body["messages"][0]["content"].as_str().unwrap().to_owned()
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

/// Always answers with the same text.
async fn replying(text: impl Into<String>) -> Loopback {
    let text = text.into();
    loopback(move |_, _| text.clone()).await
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

/// A provider with no credential, as on a machine without an API key.
#[derive(Debug)]
struct KeylessModel;

impl UtilityModel for KeylessModel {
    fn provider_id(&self) -> &str {
        "keyless"
    }

    fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        Err(UtilityModelError::NoCredentials {
            task,
            provider: "keyless".into(),
            tried: vec![task.model_env().into()],
        })
    }
}

fn state_with(model: Arc<dyn UtilityModel>) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        utility_model: Some(model),
        ..Default::default()
    })
}

fn state_for(server: &Loopback) -> (Arc<ServerState>, tempfile::TempDir) {
    state_with(Arc::new(LoopbackModel {
        endpoint: server.endpoint.clone(),
    }))
}

fn product(state: &ServerState) -> String {
    state
        .work_db
        .create_product(
            CreateProductInput::builder()
                .name("Followups")
                .repo_remote_url("https://github.com/example/repository")
                .build(),
        )
        .unwrap()
        .id
}

fn chore(state: &ServerState, product: &str, name: &str) -> String {
    state
        .work_db
        .create_chore(CreateChoreInput::builder().product_id(product).name(name).build())
        .unwrap()
        .id
}

#[derive(Clone)]
struct SeedTurn {
    seq: i64,
    owner: &'static str,
    reply: &'static str,
    latent: Vec<String>,
}

impl SeedTurn {
    fn new(seq: i64, owner: &'static str, reply: &'static str) -> Self {
        Self {
            seq,
            owner,
            reply,
            latent: Vec::new(),
        }
    }

    fn started_at(&self) -> i64 {
        BASE_MS + self.seq * 60_000
    }
}

const SESSION: &str = "gen-followups";

fn turn_uid(seq: i64) -> String {
    format!("{SESSION}:turn:{seq}")
}

fn message(role: CoordinatorChatMessageRole, text: &str, seq: u64, ts_ms: u64, id: &str) -> CoordinatorChatItem {
    CoordinatorChatItem {
        id: id.to_owned(),
        seq,
        updated_seq: seq,
        ts_ms,
        kind: CoordinatorChatItemKind::Message(CoordinatorChatMessageItem::builder().role(role).text(text).build()),
    }
}

fn items_of(turn: &SeedTurn) -> Vec<(String, CoordinatorChatItem)> {
    let at = turn.started_at() as u64;
    vec![
        (
            format!("{}:operator", turn_uid(turn.seq)),
            message(
                CoordinatorChatMessageRole::Operator,
                turn.owner,
                turn.seq as u64 * 2,
                at,
                &format!("operator-{}", turn.seq),
            ),
        ),
        (
            format!("{}:coordinator", turn_uid(turn.seq)),
            message(
                CoordinatorChatMessageRole::Coordinator,
                turn.reply,
                turn.seq as u64 * 2 + 1,
                at + 1,
                &format!("coordinator-{}", turn.seq),
            ),
        ),
    ]
}

/// Archive `turns` for `product` exactly as the live archiver would.
fn seed_history(state: &ServerState, product: &str, turns: &[SeedTurn]) {
    let inputs: Vec<_> = turns
        .iter()
        .map(|turn| {
            let items = items_of(turn)
                .into_iter()
                .enumerate()
                .map(|(i, (uid, item))| {
                    CoordinatorHistoryItemInput::builder()
                        .item_uid(uid)
                        .item_id(item.id.clone())
                        .item_seq(item.seq as i64)
                        .created_at_ms(turn.started_at() + i as i64)
                        .item_kind("message")
                        .item_json(serde_json::to_string(&item).unwrap())
                        .searchable_text(if i == 0 { turn.owner } else { turn.reply })
                        .build()
                })
                .collect();
            CoordinatorHistoryTurnInput::builder()
                .turn_uid(turn_uid(turn.seq))
                .turn_seq(turn.seq)
                .primary_product_id(product)
                .product_ids(vec![product.to_owned()])
                .product_source("selected_product")
                .owner_excerpt(turn.owner)
                .reply_excerpt(turn.reply)
                .latent_work_items(turn.latent.clone())
                .started_at_ms(turn.started_at())
                .ended_at_ms(turn.started_at() + 5_000)
                .items(items)
                .build()
        })
        .collect();
    state
        .work_db
        .persist_coordinator_history_session(
            &CoordinatorHistorySessionInput::builder()
                .session_id(SESSION)
                .source_key(SESSION)
                .source_kind("chat_generation")
                .generation_id(SESSION)
                .driver("claude")
                .started_at_ms(BASE_MS)
                .build(),
            &inputs,
        )
        .unwrap();
}

fn pending(product: &str, turn: &SeedTurn) -> PendingTurn {
    PendingTurn::builder()
        .turn_uid(turn_uid(turn.seq))
        .product_id(product)
        .product_source("selected_product")
        .owner(turn.owner)
        .reply(turn.reply)
        .started_at_ms(turn.started_at())
        .build()
}

fn work_for(product: &str, turn: &SeedTurn) -> Work {
    Work::from_turns(vec![pending(product, turn)])
}

fn titles(ids: &[&str]) -> Work {
    Work::from_titles(ids.iter().map(|id| (*id).to_owned()).collect())
}

fn thread_ids_for(state: &ServerState, turn: &SeedTurn) -> Vec<String> {
    state
        .work_db
        .coordinator_turn_threads(&turn_uid(turn.seq))
        .unwrap()
        .into_iter()
        .map(|thread| thread.id)
        .collect()
}

fn all_threads(state: &ServerState, product: &str) -> Vec<CoordinatorThreadSummary> {
    state
        .work_db
        .list_coordinator_threads(Some(product), true, None, 50)
        .unwrap()
}

fn save_thread(
    state: &ServerState,
    product: &str,
    id: &str,
    title: &str,
    trigger: Trigger,
) -> CoordinatorThreadSummary {
    state
        .work_db
        .save_coordinator_thread(
            &CoordinatorThreadSummary::builder()
                .id(id)
                .primary_product_id(product)
                .title(title)
                .creation_trigger(trigger)
                .created_at(BASE_MS)
                .updated_at(BASE_MS)
                .last_activity_at(BASE_MS)
                .build(),
        )
        .unwrap()
}

#[tokio::test]
async fn follow_up_on_batch_filed_chores_promotes_a_followup_thread_with_retroactive_tags() {
    let reply = json!({
        "action": "promote_prior_turns", "confidence": 0.9, "prior_turn_uids": [turn_uid(1)],
        "new_thread": {"title": "Cache cleanup chores", "status_line": "Chores queued"}
    });
    let server = replying(reply.to_string()).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let first = chore(&state, &product, "Prune stale cache");
    let second = chore(&state, &product, "Drop old CAS");
    let mut filing = SeedTurn::new(1, "File two cleanup chores for the cache", "Filed both chores.");
    filing.latent = vec![first.clone(), second.clone()];
    let unrelated = SeedTurn::new(2, "What does the engine do on startup?", "It loads state.");
    let follow_up = SeedTurn::new(3, "How are those cleanup chores doing?", "Both are queued.");
    seed_history(
        &state,
        &product,
        &[filing.clone(), unrelated.clone(), follow_up.clone()],
    );

    run(&state, work_for(&product, &follow_up)).await;

    let threads = all_threads(&state, &product);
    assert_eq!(threads.len(), 1, "{threads:?}");
    let thread = &threads[0];
    assert_eq!(thread.id, format!("thr_followup_{}", turn_uid(3)));
    assert_eq!(thread.creation_trigger, Trigger::Followup);
    assert_eq!(thread.title, "Cache cleanup chores");
    assert_eq!(thread.title_source, "utility_refined");
    assert_eq!(thread.primary_product_id, product);
    assert_eq!(
        thread.created_at,
        filing.started_at(),
        "the thread starts at the earliest tagged turn"
    );
    let linked: std::collections::BTreeSet<_> = thread
        .links
        .iter()
        .filter(|link| link.target_kind == CoordinatorThreadLinkKind::WorkItem)
        .map(|link| link.target_id.clone())
        .collect();
    assert_eq!(linked, [first, second].into_iter().collect());
    // The filing turn is tagged retroactively; the unrelated turn is not.
    assert_eq!(thread_ids_for(&state, &filing), vec![thread.id.clone()]);
    assert_eq!(thread_ids_for(&state, &follow_up), vec![thread.id.clone()]);
    assert!(thread_ids_for(&state, &unrelated).is_empty());
    let page = state
        .work_db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 50)
        .unwrap();
    assert_eq!(page.items.len(), 4, "both exchanges are filterable by the new thread");
    // The prompt offered the earlier turns and fenced them as data.
    assert_eq!(server.calls(), 1);
    let prompt = server.prompt(0);
    for needle in [
        "File two cleanup chores for the cache",
        "How are those cleanup chores doing?",
        turn_uid(1).as_str(),
    ] {
        assert!(prompt.contains(needle), "{needle}");
    }
    assert!(prompt.contains("<<<NEWEST_OWNER "));
}

#[tokio::test]
async fn one_off_question_stays_unthreaded() {
    let server = replying(r#"{"action":"none","confidence":0.95}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let answered = SeedTurn::new(1, "What is a CAS?", "Content-addressable storage.");
    let next = SeedTurn::new(2, "Unrelated: what time zone is the build farm in?", "UTC.");
    seed_history(&state, &product, &[answered.clone(), next.clone()]);

    run(&state, work_for(&product, &next)).await;

    assert_eq!(server.calls(), 1);
    assert!(all_threads(&state, &product).is_empty());
    assert!(thread_ids_for(&state, &answered).is_empty());
    assert!(thread_ids_for(&state, &next).is_empty());
}

#[tokio::test]
async fn unsure_or_ungrounded_answers_change_nothing() {
    let server = loopback(|call, _| {
        let reply = match call {
            1 => json!({"action":"promote_prior_turns","confidence":0.5,"prior_turn_uids":[turn_uid(1)],"new_thread":{"title":"T"}}),
            2 => json!({"action":"promote_prior_turns","confidence":0.99,"prior_turn_uids":["invented"],"new_thread":{"title":"T"}}),
            _ => json!({"action":"attach_existing","confidence":0.99,"thread_ids":["thr_invented"]}),
        };
        reply.to_string()
    })
    .await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let earlier = SeedTurn::new(1, "Draft the rollout notes", "Drafted.");
    let current = SeedTurn::new(2, "Thanks", "Anytime.");
    seed_history(&state, &product, &[earlier.clone(), current.clone()]);

    for _ in 0..3 {
        run(&state, work_for(&product, &current)).await;
    }

    assert_eq!(server.calls(), 3);
    assert!(all_threads(&state, &product).is_empty());
    assert!(thread_ids_for(&state, &earlier).is_empty() && thread_ids_for(&state, &current).is_empty());
}

#[tokio::test]
async fn a_turn_with_nothing_to_continue_is_only_asked_about_as_a_new_request() {
    let server = replying(r#"{"action":"none"}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let only = SeedTurn::new(1, "Hello", "Hi.");
    seed_history(&state, &product, std::slice::from_ref(&only));
    let flag = boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG;
    state.feature_flags.set(flag, false).unwrap();

    run(&state, work_for(&product, &only)).await;

    assert_eq!(server.calls(), 0);

    state.feature_flags.set(flag, true).unwrap();
    run(&state, work_for(&product, &only)).await;

    assert_eq!(server.calls(), 1);
    assert!(all_threads(&state, &product).is_empty());
}

#[tokio::test]
async fn conversational_continuation_attaches_to_the_offered_thread_and_reactivates_it() {
    let server = replying(r#"{"action":"attach_existing","confidence":0.9,"thread_ids":["thr_cache"]}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let question = SeedTurn::new(1, "Compare the cache options", "Option A or option B?");
    let answer = SeedTurn::new(2, "Yes, go with option B", "Going with B.");
    seed_history(&state, &product, &[question.clone(), answer.clone()]);
    let mut thread = save_thread(&state, &product, "thr_cache", "Cache options", Trigger::Followup);
    thread.status = CoordinatorThreadStatus::Reported;
    thread.reported_at = Some(BASE_MS + 1);
    state.work_db.save_coordinator_thread(&thread).unwrap();
    state
        .work_db
        .tag_coordinator_thread_turn("thr_cache", &turn_uid(1), "engine_work_item", BASE_MS)
        .unwrap();

    run(&state, work_for(&product, &answer)).await;

    assert_eq!(thread_ids_for(&state, &answer), vec!["thr_cache".to_owned()]);
    let thread = state.work_db.get_coordinator_thread("thr_cache").unwrap().unwrap();
    assert_eq!(thread.status, CoordinatorThreadStatus::Active);
    assert_eq!(thread.reported_at, None);
    assert!(thread.last_activity_at >= answer.started_at());
    assert_eq!(all_threads(&state, &product).len(), 1, "no second thread is created");
    // The model saw the thread's last exchange so it could recognise the answer.
    assert!(server.prompt(0).contains("Option A or option B?"));
}

#[tokio::test]
async fn keyless_provider_degrades_without_changing_anything() {
    let (state, _dir) = state_with(Arc::new(KeylessModel));
    let product = product(&state);
    let earlier = SeedTurn::new(1, "File a cleanup chore", "Filed.");
    let current = SeedTurn::new(2, "How is that going?", "Queued.");
    seed_history(&state, &product, &[earlier.clone(), current.clone()]);
    save_thread(&state, &product, "thr_agent", "Explore", Trigger::Subagent);

    run(
        &state,
        Work::from_turns_and_titles(vec![pending(&product, &current)], vec!["thr_agent".to_owned()]),
    )
    .await;

    assert!(thread_ids_for(&state, &current).is_empty());
    let threads = all_threads(&state, &product);
    assert_eq!(threads.len(), 1);
    assert_eq!(
        (threads[0].title.as_str(), threads[0].title_source.as_str()),
        ("Explore", "seed")
    );
}

#[tokio::test]
async fn seed_titles_are_hidden_from_list_while_naming_is_in_flight() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let (entered_tx, release_rx) = (entered.clone(), release.clone());
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let _body = read_request(&mut stream).await;
            entered_tx.notify_one();
            release_rx.notified().await;
            let payload =
                json!({"content":[{"type":"text","text":r#"{"title":"Option B retry policy"}"#}]}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    let (state, _dir) = state_with(Arc::new(LoopbackModel { endpoint }));
    let product = product(&state);
    let turn = SeedTurn::new(1, "Yes, go with option B", "I will use option B.");
    seed_history(&state, &product, std::slice::from_ref(&turn));
    save_thread(&state, &product, "thr_seed", "Retry uploads", Trigger::WorkItem);
    state
        .work_db
        .tag_coordinator_thread_turn("thr_seed", &turn_uid(1), "engine_turn", BASE_MS)
        .unwrap();

    let state_for_run = state.clone();
    let naming = tokio::spawn(async move {
        run(&state_for_run, titles(&["thr_seed"])).await;
    });
    entered.notified().await;

    let during = coordinator_threads::list(&state.work_db, Some(&product), true, None, true).unwrap();
    assert!(
        during.is_empty(),
        "unsettled seed thread must not be listed while naming is in flight: {during:?}"
    );
    let shown_when_disabled = coordinator_threads::list(&state.work_db, Some(&product), true, None, false).unwrap();
    assert_eq!(
        shown_when_disabled.len(),
        1,
        "seed thread must be listed immediately when hide_until_named is disabled"
    );

    release.notify_one();
    naming.await.unwrap();

    let after = coordinator_threads::list(&state.work_db, Some(&product), true, None, true).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].title, "Option B retry policy");
    assert_eq!(after[0].title_source, "utility_refined");
}

#[tokio::test]
async fn new_seed_titles_fall_back_to_the_work_item_name_without_a_model_credential() {
    let (state, _dir) = state_with(Arc::new(KeylessModel));
    let product = product(&state);
    let turn = SeedTurn::new(1, "Sounds good, go ahead", "Starting.");
    seed_history(&state, &product, std::slice::from_ref(&turn));
    save_thread(&state, &product, "thr_seed", "Retry uploads", Trigger::WorkItem);
    state
        .work_db
        .tag_coordinator_thread_turn("thr_seed", &turn_uid(1), "engine_turn", BASE_MS)
        .unwrap();

    run(&state, titles(&["thr_seed"])).await;

    let stored = state.work_db.get_coordinator_thread("thr_seed").unwrap().unwrap();
    assert_eq!(stored.title, "Retry uploads");
    assert_eq!(stored.title_source, "work_item");
    let listed = coordinator_threads::list(&state.work_db, Some(&product), true, None, true).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "Retry uploads");
}

#[tokio::test]
async fn seed_titles_are_polished_once_and_settled_titles_are_kept() {
    let server = replying(r#"{"title":"Remote cache CAS migration."}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let launch = SeedTurn::new(
        1,
        "Look into moving the remote cache to two CAS backends",
        "Starting an agent.",
    );
    seed_history(&state, &product, std::slice::from_ref(&launch));
    save_thread(&state, &product, "thr_seed", "Explore", Trigger::Subagent);
    state
        .work_db
        .tag_coordinator_thread_turn("thr_seed", &turn_uid(1), "engine_subagent", BASE_MS)
        .unwrap();
    for (id, title, source) in [
        ("thr_manual", "My own name", "manual"),
        ("thr_work", "Cache rollout", "work_item"),
        ("thr_refined", "Earlier polish", "utility_refined"),
    ] {
        let mut thread = save_thread(&state, &product, id, title, Trigger::Subagent);
        thread.title_source = source.to_owned();
        state.work_db.save_coordinator_thread(&thread).unwrap();
    }

    run(&state, titles(&["thr_seed", "thr_manual", "thr_work", "thr_refined"])).await;

    let title_of = |id: &str| {
        let thread = state.work_db.get_coordinator_thread(id).unwrap().unwrap();
        (thread.title, thread.title_source)
    };
    assert_eq!(
        title_of("thr_seed"),
        ("Remote cache CAS migration".to_owned(), "utility_refined".to_owned())
    );
    assert_eq!(title_of("thr_manual"), ("My own name".to_owned(), "manual".to_owned()));
    assert_eq!(
        title_of("thr_work"),
        ("Cache rollout".to_owned(), "work_item".to_owned())
    );
    assert_eq!(
        title_of("thr_refined"),
        ("Earlier polish".to_owned(), "utility_refined".to_owned())
    );
    assert_eq!(server.calls(), 1, "only the seed title reaches the model");
    let prompt = server.prompt(0);
    assert!(prompt.contains("Explore") && prompt.contains("two CAS backends"));

    // Polish is one-time: the settled title is never offered again.
    run(&state, titles(&["thr_seed"])).await;
    assert_eq!(server.calls(), 1);
    assert!(
        state
            .work_db
            .settle_coordinator_thread_seed_title("thr_manual", "Overwritten", "utility_refined", BASE_MS)
            .unwrap()
            .is_none()
    );
    assert_eq!(title_of("thr_manual").0, "My own name");
}

fn imported(turn: &SeedTurn, started: i64, ended: i64) -> ImportedHistoryTurn {
    let items = items_of(turn)
        .into_iter()
        .map(|(uid, item)| {
            ImportedHistoryItem::builder()
                .item_uid(uid)
                .item_id(item.id.clone())
                .item_seq(item.seq)
                .created_at_ms(item.ts_ms)
                .item_kind("message")
                .item(item)
                .build()
        })
        .collect();
    ImportedHistoryTurn::builder()
        .turn_uid(turn_uid(turn.seq))
        .turn_seq(turn.seq as u64)
        .owner_excerpt(turn.owner)
        .reply_excerpt(turn.reply)
        .started_at_ms(started as u64)
        .ended_at_ms(ended as u64)
        .items(items)
        .build()
}

fn span(turn: &SeedTurn, kind: TurnKind, completed: bool, active_thread: Option<&str>) -> TurnSpan {
    TurnSpan::builder()
        .turn_id(format!("operator-{}", turn.seq))
        .item_ids(items_of(turn).into_iter().map(|(_, item)| item.id).collect())
        .completed(completed)
        .kind(kind)
        .maybe_active_thread_id(active_thread)
        .build()
}

#[tokio::test]
async fn tracker_selects_each_fresh_unthreaded_completed_owner_turn_once() {
    let (state, _dir) = state_with(Arc::new(KeylessModel));
    let product = product(&state);
    let turns: Vec<SeedTurn> = (1..=7)
        .map(|seq| SeedTurn::new(seq, "Owner message", "Coordinator reply"))
        .collect();
    seed_history(&state, &product, &turns);
    save_thread(&state, &product, "thr_open", "Open thread", Trigger::Followup);
    state
        .work_db
        .tag_coordinator_thread_turn("thr_open", &turn_uid(2), "engine_work_item", BASE_MS)
        .unwrap();
    let now = BASE_MS + 10 * 60_000;
    let fresh = |turn: &SeedTurn| imported(turn, now - 60_000, now - 55_000);
    let stale = imported(&turns[2], now - 3_600_000, now - 3_595_000);
    let history = vec![
        fresh(&turns[0]),
        fresh(&turns[1]),
        stale,
        fresh(&turns[3]),
        fresh(&turns[4]),
        fresh(&turns[5]),
    ];
    let attribution = AttributionSnapshot {
        turns: vec![
            span(&turns[2], TurnKind::Operator, true, None), // too old (oldest)
            span(&turns[0], TurnKind::Operator, true, None),
            span(&turns[1], TurnKind::Operator, true, None), // already threaded
            span(&turns[3], TurnKind::Operator, false, None), // still running
            span(&turns[4], TurnKind::Autonomous, true, None), // not a human turn
            span(&turns[5], TurnKind::Operator, true, Some("thr_open")), // filtered send
        ],
        ..Default::default()
    };
    let mut agent = save_thread(&state, &product, "thr_agent", "Agent", Trigger::Subagent);
    let mut settled = save_thread(&state, &product, "thr_settled", "Named", Trigger::Subagent);
    settled.title_source = "manual".to_owned();
    agent.title_source = "seed".to_owned();
    let upserted = vec![agent, settled];

    let mut tracker = Tracker::default();
    let work = tracker.collect(&state, &attribution, &history, &upserted, now);
    assert_eq!(
        work.turns.iter().map(|turn| turn.turn_uid.clone()).collect::<Vec<_>>(),
        vec![turn_uid(1)]
    );
    assert_eq!(work.turns[0].product_id, product);
    assert_eq!(work.titles, vec!["thr_agent".to_owned()]);

    let again = tracker.collect(&state, &attribution, &history, &upserted, now);
    assert!(again.is_empty(), "a turn and a title are offered to the model once");

    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_THREAD_FOLLOWUP_CLASSIFIER_FLAG, false)
        .unwrap();
    let off = Tracker::default().collect(&state, &attribution, &history, &upserted, now);
    assert!(off.turns.is_empty(), "the kill switch stops turn classification");
    assert_eq!(
        off.titles,
        vec!["thr_agent".to_owned()],
        "seed threads still settle to their fallback name when classification is off"
    );
}

#[tokio::test]
async fn seed_title_polish_waits_for_exchanges_before_locking_the_title() {
    let server = replying(r#"{"title":"Remote cache CAS migration."}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let launch = SeedTurn::new(
        1,
        "Look into moving the remote cache to two CAS backends",
        "Starting an agent.",
    );
    seed_history(&state, &product, std::slice::from_ref(&launch));
    let seed = save_thread(&state, &product, "thr_seed", "Explore", Trigger::Subagent);
    let upserted = vec![seed];
    let now = BASE_MS + 60_000;
    let mut tracker = Tracker::default();

    let work = tracker.collect(&state, &AttributionSnapshot::default(), &[], &upserted, now);
    assert_eq!(work.titles, vec!["thr_seed".to_owned()]);
    run(&state, work).await;
    assert_eq!(server.calls(), 0, "no model call without thread exchanges");
    let thread = state.work_db.get_coordinator_thread("thr_seed").unwrap().unwrap();
    assert_eq!(
        (thread.title.as_str(), thread.title_source.as_str()),
        ("Explore", "seed")
    );

    let retry = tracker.collect(&state, &AttributionSnapshot::default(), &[], &upserted, now);
    assert_eq!(
        retry.titles,
        vec!["thr_seed".to_owned()],
        "empty excerpts do not consume polish"
    );

    state
        .work_db
        .tag_coordinator_thread_turn("thr_seed", &turn_uid(1), "engine_subagent", BASE_MS)
        .unwrap();
    run(&state, retry).await;
    let thread = state.work_db.get_coordinator_thread("thr_seed").unwrap().unwrap();
    assert_eq!(
        (thread.title.as_str(), thread.title_source.as_str()),
        ("Remote cache CAS migration", "utility_refined")
    );
    assert_eq!(server.calls(), 1);
    let settled = tracker.collect(&state, &AttributionSnapshot::default(), &[], &upserted, now);
    assert!(settled.titles.is_empty(), "applied polish is not offered again");
}

#[tokio::test]
async fn tracker_stops_at_stale_spans_and_prunes_classified_ids() {
    let (state, _dir) = state_with(Arc::new(KeylessModel));
    let product = product(&state);
    let fresh_turn = SeedTurn::new(2, "Owner message", "Coordinator reply");
    let stale_turn = SeedTurn::new(1, "Old owner message", "Old reply");
    seed_history(&state, &product, &[stale_turn.clone(), fresh_turn.clone()]);
    let now = BASE_MS + 10 * 60_000;
    let fresh = imported(&fresh_turn, now - 60_000, now - 55_000);
    let stale = imported(&stale_turn, now - 3_600_000, now - 3_595_000);
    let attribution = AttributionSnapshot {
        turns: vec![
            span(&stale_turn, TurnKind::Operator, true, None),
            span(&fresh_turn, TurnKind::Operator, true, None),
        ],
        ..Default::default()
    };
    let mut tracker = Tracker::default();
    let work = tracker.collect(&state, &attribution, &[stale.clone(), fresh.clone()], &[], now);
    assert_eq!(
        work.turns.iter().map(|turn| turn.turn_uid.clone()).collect::<Vec<_>>(),
        vec![turn_uid(2)]
    );

    let empty = tracker.collect(&state, &AttributionSnapshot::default(), &[], &[], now);
    assert!(empty.turns.is_empty());

    let again = tracker.collect(&state, &attribution, &[stale, fresh], &[], now);
    assert_eq!(
        again.turns.iter().map(|turn| turn.turn_uid.clone()).collect::<Vec<_>>(),
        vec![turn_uid(2)],
        "dropping a turn from the snapshot prunes its classified id"
    );
}

#[tokio::test]
async fn startup_import_sweeps_preexisting_seed_rows() {
    let (state, _dir) = state_with(Arc::new(KeylessModel));
    let product = product(&state);
    let turn = SeedTurn::new(1, "Investigate flaky cache test", "Looking into it.");
    seed_history(&state, &product, std::slice::from_ref(&turn));
    // Pre-existing seed row with no exchanges settles immediately.
    save_thread(&state, &product, "thr_seed_empty", "Empty seed", Trigger::Subagent);
    // Pre-existing seed row with an exchange is published and queued through the
    // chokepoint, settling to its fallback name without a credential.
    save_thread(
        &state,
        &product,
        "thr_seed_with_turn",
        "Cache flakiness",
        Trigger::WorkItem,
    );
    state
        .work_db
        .tag_coordinator_thread_turn("thr_seed_with_turn", &turn_uid(1), "engine_work_item", BASE_MS)
        .unwrap();

    assert!(
        coordinator_threads::list(&state.work_db, Some(&product), true, None, true)
            .unwrap()
            .is_empty(),
        "seed rows are hidden while hide_until_named is enabled"
    );

    super::super::coordinator_history::run_startup_history_import(&state, true)
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let listed = coordinator_threads::list(&state.work_db, Some(&product), true, None, true).unwrap();
            if listed.len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("startup import must settle all pre-existing seed rows");

    let empty = state.work_db.get_coordinator_thread("thr_seed_empty").unwrap().unwrap();
    assert_eq!(
        (empty.title.as_str(), empty.title_source.as_str()),
        ("Empty seed", "work_item")
    );
    let with_turn = state
        .work_db
        .get_coordinator_thread("thr_seed_with_turn")
        .unwrap()
        .unwrap();
    assert_eq!(
        (with_turn.title.as_str(), with_turn.title_source.as_str()),
        ("Cache flakiness", "work_item")
    );
}

#[tokio::test]
async fn publish_chokepoint_queues_and_settles_seed_thread_from_work_reconciliation() {
    let server = replying(r#"{"title":"Queued investigation topic"}"#).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let turn = SeedTurn::new(1, "Investigate the cache timeout", "Filed it.");
    seed_history(&state, &product, std::slice::from_ref(&turn));
    let chore = state
        .work_db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product)
                .name("Queued investigation")
                .build(),
        )
        .unwrap();
    state
        .work_db
        .record_coordinator_latent_work(&turn_uid(1), std::slice::from_ref(&chore.id))
        .unwrap();
    let question = serde_json::to_string(&boss_protocol::OperatorQuestion {
        text: "Should this retry?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Choose whether to retry.".into(),
    })
    .unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id,work_item_id,question_json,status,created_at)
             VALUES ('question-followup',?1,?2,'open','2026-12-24')",
            [chore.id.as_str(), question.as_str()],
        )
        .unwrap();

    let changes = boss_coordinator_thread_reconciler::reconcile_work_with_notice_policy(
        &state.work_db,
        std::slice::from_ref(&chore.id),
        BASE_MS + 1000,
        true,
        false,
    )
    .unwrap();
    let created_id = format!("thr_followup_{}", chore.id);
    assert!(
        changes
            .threads
            .iter()
            .any(|t| t.id == created_id && t.title_source == "seed")
    );

    coordinator_threads::publish_changes(&state, changes).await;

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let thread = state.work_db.get_coordinator_thread(&created_id).unwrap().unwrap();
            if thread.title_source != "seed" {
                assert_eq!(thread.title, "Queued investigation topic");
                assert_eq!(thread.title_source, "utility_refined");
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("publish chokepoint must queue and settle work-reconciled seed threads");
    assert_eq!(server.calls(), 1);
}
