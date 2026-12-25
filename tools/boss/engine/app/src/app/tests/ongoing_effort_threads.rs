//! Tier-2 Trigger-3 promotion: sustained pre-project/cross-project technical
//! effort classification, threshold enforcement, and engine_backfill tags.
use super::super::coordinator_thread_followup::{PendingTurn, Work, run};
use super::*;
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem, CoordinatorChatMessageRole,
    CoordinatorThreadCreationTrigger as Trigger, CreateProductInput,
};
use boss_work_db::WorkDbTestCreators;
use boss_work_db::{CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput};
use serde_json::json;

const BASE_MS: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;

use super::coordinator_model_loopback::{Loopback, LoopbackModel, loopback};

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

#[test]
fn archive_reconciliation_promotes_once_and_obeys_the_runtime_switch() {
    let (state, _dir) = test_server_state();
    let product = product(&state);
    let project = state
        .work_db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&product)
                .name("Cache rollout")
                .autostart(false)
                .build(),
        )
        .unwrap();
    for (seq, session) in [(1, "a"), (2, "b"), (3, "c")] {
        seed_turn(
            &state,
            session,
            seq,
            &product,
            BASE_MS + seq * MINUTE,
            "Coordinate cache rollout",
            &[format!("project:{}", project.id)],
        );
    }
    let flag = boss_feature_flags::COORDINATOR_ONGOING_EFFORT_THREADS_FLAG;
    state.feature_flags.set(flag, false).unwrap();
    let reconcile = || {
        super::super::ongoing_effort_threads::reconcile_after_archive(
            &state,
            &["c:turn:3".into()],
            &[],
            BASE_MS + 5 * MINUTE,
        )
        .unwrap()
    };
    assert!(reconcile().threads.is_empty());
    state.feature_flags.set(flag, true).unwrap();
    let changed = reconcile();
    assert_eq!(changed.threads.len(), 1);
    assert_eq!(changed.tags.len(), 6);
    assert_eq!(
        changed.threads[0].primary_project_id.as_deref(),
        Some(project.id.as_str())
    );
    assert!(reconcile().threads.is_empty());
    state
        .work_db
        .set_coordinator_thread_closed(&changed.threads[0].id, true, BASE_MS + 6 * MINUTE)
        .unwrap();
    assert!(reconcile().threads.is_empty());
}

#[tokio::test]
async fn semantic_action_is_disabled_without_disabling_other_followups() {
    let server = loopback(|_, body| {
        assert!(!body.contains("promote_ongoing_effort"));
        json!({"action":"none"}).to_string()
    })
    .await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_ONGOING_EFFORT_THREADS_FLAG, false)
        .unwrap();
    for seq in 1..=3 {
        seed_turn(
            &state,
            "a",
            seq,
            &product,
            BASE_MS + seq * 31 * MINUTE,
            "Investigate cache corruption",
            &[],
        );
    }
    run(
        &state,
        Work::from_turns(vec![pending(
            "a:turn:3",
            &product,
            "Investigate cache corruption",
            BASE_MS + 93 * MINUTE,
        )]),
    )
    .await;
    assert_eq!(server.calls(), 1);
}

#[tokio::test]
async fn semantic_promotion_links_owner_focus_and_ignores_reply_only_projects() {
    let server = loopback(|_, _| {
        json!({"action":"promote_ongoing_effort", "confidence":0.95,
        "prior_turn_uids":["a:turn:1","a:turn:2"],
        "new_thread":{"title":"Cache investigation", "status_line":"Tracing"}})
        .to_string()
    })
    .await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let create = |name| {
        state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product)
                    .name(name)
                    .autostart(false)
                    .build(),
            )
            .unwrap()
    };
    let passing = create("Zebra rollout");
    let focus = create("Cache investigation");
    let refs = vec![format!("project:{}", passing.id), format!("project:{}", focus.id)];
    for seq in 1..=3 {
        seed_turn(
            &state,
            "a",
            seq,
            &product,
            BASE_MS + seq * 31 * MINUTE,
            "Continue Cache investigation",
            &refs,
        );
    }
    run(
        &state,
        Work::from_turns(vec![pending(
            "a:turn:3",
            &product,
            "Continue Cache investigation",
            BASE_MS + 93 * MINUTE,
        )]),
    )
    .await;
    let threads = state
        .work_db
        .list_coordinator_threads(Some(&product), true, None, 10)
        .unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].primary_project_id.as_deref(), Some(focus.id.as_str()));
    assert!(!threads[0].links.iter().any(|link| link.target_id == passing.id));
}

#[tokio::test]
async fn semantic_promotion_rechecks_ownership_after_the_model_call() {
    let state_slot = Arc::new(std::sync::Mutex::new(None::<Arc<ServerState>>));
    let on_request = state_slot.clone();
    let server = loopback(move |_, _| {
        let state = on_request.lock().unwrap().clone().unwrap();
        let product: String = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT primary_product_id FROM coordinator_history_turns WHERE turn_uid='a:turn:1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let existing = boss_protocol::CoordinatorThreadSummary::builder()
            .id("concurrent")
            .primary_product_id(product)
            .title("Concurrent request")
            .creation_trigger(Trigger::Followup)
            .created_at(BASE_MS)
            .updated_at(BASE_MS)
            .last_activity_at(BASE_MS)
            .build();
        state.work_db.save_coordinator_thread(&existing).unwrap();
        state
            .work_db
            .tag_coordinator_thread_turn(&existing.id, "a:turn:1", "utility_followup", BASE_MS)
            .unwrap();
        json!({"action":"promote_ongoing_effort", "confidence":0.95,
            "prior_turn_uids":["a:turn:1","a:turn:2"],
            "new_thread":{"title":"Cache investigation", "status_line":"Tracing"}})
        .to_string()
    })
    .await;
    let (state, _dir) = state_for(&server);
    *state_slot.lock().unwrap() = Some(state.clone());
    let product = product(&state);
    for seq in 1..=3 {
        seed_turn(
            &state,
            "a",
            seq,
            &product,
            BASE_MS + seq * 31 * MINUTE,
            "Investigate recurring cache corruption",
            &[],
        );
    }
    run(
        &state,
        Work::from_turns(vec![pending(
            "a:turn:3",
            &product,
            "Investigate recurring cache corruption",
            BASE_MS + 93 * MINUTE,
        )]),
    )
    .await;
    let threads = state
        .work_db
        .list_coordinator_threads(Some(&product), true, None, 10)
        .unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].id, "concurrent");
    assert!(state.work_db.coordinator_turn_threads("a:turn:3").unwrap().is_empty());
}

#[test]
fn archive_adoption_keeps_ambiguous_multi_project_efforts_without_a_primary() {
    let (state, _dir) = test_server_state();
    let product = product(&state);
    let create = |name| {
        state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product)
                    .name(name)
                    .autostart(false)
                    .build(),
            )
            .unwrap()
    };
    let a = create("Cache");
    let b = create("Rollout");
    let topic = boss_protocol::CoordinatorThreadSummary::builder()
        .id("multi_project")
        .primary_product_id(&product)
        .title("Cache rollout")
        .creation_trigger(Trigger::OngoingEffort)
        .links(
            [a, b]
                .iter()
                .map(|project| boss_protocol::CoordinatorThreadLink {
                    target_kind: boss_protocol::CoordinatorThreadLinkKind::Project,
                    target_id: project.id.clone(),
                    product_id: None,
                })
                .collect(),
        )
        .created_at(BASE_MS)
        .updated_at(BASE_MS)
        .last_activity_at(BASE_MS)
        .build();
    let topic = state.work_db.save_coordinator_thread(&topic).unwrap();
    let changed =
        super::super::ongoing_effort_threads::reconcile_after_archive(&state, &[], &[topic], BASE_MS + MINUTE).unwrap();
    assert_eq!(changed.threads.len(), 1);
    assert!(changed.threads[0].primary_project_id.is_none());
    assert!(changed.removed.is_empty());
}

mod promotion_regressions;
