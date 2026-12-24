//! Board invalidations are routed by class (hub-and-spoke design §2.4): a
//! runtime-class push names cards whose runtime fields changed and costs the
//! engine nothing beyond the push, while a structural push keeps the
//! product-wide reconcile and tells subscribers to re-read the whole board.
//!
//! These tests drive the real emitters and handlers and observe three things
//! a consumer or an operator depends on: the `class` on the wire, the
//! counters, and whether the product was reconciled.

use super::*;
use boss_engine_dispatch::coordinator::ExecutionPublisher;
use boss_engine_runtime::board_invalidation_metrics as metrics;
use boss_engine_runtime::test_support::create_test_product_with_repo;
use boss_protocol::{
    CreateProjectInput, CreateTaskInput, InvalidationClass, SetTaskDocPointerInput, TopicEventPayload, WorkItem,
    WorkItemPatch, work_product_topic,
};
use boss_work_db::WorkDbTestCreators;

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Seeded {
    state: TestServer,
    #[builder(name = dir)]
    _dir: tempfile::TempDir,
    product_id: String,
    task_id: String,
    topic: String,
    watcher: Arc<SessionSink>,
}

/// A product with one dispatchable project task whose execution row has not
/// been minted: the first reconcile mints it, so "was the product reconciled"
/// is visible as "does the task have an execution".
async fn seeded() -> Seeded {
    let (state, dir) = test_server_state();
    let product = create_test_product_with_repo(&state.work_db, "InvalidationRouting", Some("git@example.com:r/r.git"));
    let project = state
        .work_db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Routing project".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .expect("create project");
    let task = state
        .work_db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id)
                .name("Routed task")
                .autostart(true)
                .build(),
        )
        .expect("create task");
    assert!(
        state.work_db.list_executions(Some(&task.id)).unwrap().is_empty(),
        "seeding must leave the product unreconciled"
    );
    let topic = work_product_topic(&product.id);
    let watcher = make_session_sink();
    state
        .topic_broker
        .register_session("session-watcher", watcher.clone())
        .await;
    state
        .topic_broker
        .subscribe("session-watcher", std::slice::from_ref(&topic))
        .await;
    Seeded::builder()
        .state(state)
        .dir(dir)
        .product_id(product.id)
        .task_id(task.id)
        .topic(topic)
        .watcher(watcher)
        .build()
}

fn dispatch(state: &TestServer, sink: &Arc<SessionSink>, request_id: &str) -> Dispatch {
    state.dispatch_ctx(sink, "session-routing", request_id)
}

/// The `(class, reason, item_ids)` of a work invalidation envelope.
fn invalidation_of(envelope: FrontendEventEnvelope) -> (InvalidationClass, String, Vec<String>) {
    match envelope.payload {
        FrontendEvent::TopicEvent {
            event:
                TopicEventPayload::WorkInvalidated {
                    class,
                    reason,
                    item_ids,
                    ..
                },
            ..
        } => (class, reason, item_ids),
        other => panic!("expected only work invalidations, got {other:?}"),
    }
}

/// The next work invalidation the watcher is sent. Pushes on one topic that
/// are published before the session drains fold into one (see the coalescing
/// tests below), so a test that wants to see each push takes it before
/// publishing the next.
async fn next_push(watcher: &Arc<SessionSink>) -> (InvalidationClass, String, Vec<String>) {
    invalidation_of(watcher.next().await.expect("a push is queued"))
}

/// The `(class, reason, item_ids)` of every work invalidation still queued.
async fn pushed(watcher: &Arc<SessionSink>) -> Vec<(InvalidationClass, String, Vec<String>)> {
    watcher.close();
    let mut pushes = Vec::new();
    while let Some(envelope) = watcher.next().await {
        pushes.push(invalidation_of(envelope));
    }
    pushes
}

#[tokio::test]
async fn a_runtime_mutation_push_skips_the_reconcile_and_a_structural_one_keeps_it() {
    let seeded = seeded().await;
    let state = &seeded.state;

    publish_runtime_work_invalidation(
        state,
        "session-routing",
        "req-runtime",
        vec![seeded.topic.clone()],
        "task_doc_pointer_set",
        Some(seeded.product_id.clone()),
        vec![seeded.task_id.clone()],
    )
    .await;
    assert!(
        state.work_db.list_executions(Some(&seeded.task_id)).unwrap().is_empty(),
        "a runtime-class mutation must not pay a product-wide reconcile"
    );
    let runtime_push = next_push(&seeded.watcher).await;

    publish_work_invalidation(
        state,
        "session-routing",
        "req-structural",
        vec![seeded.topic.clone()],
        "work_item_updated",
        Some(seeded.product_id.clone()),
        vec![seeded.task_id.clone()],
    )
    .await;
    assert!(
        !state.work_db.list_executions(Some(&seeded.task_id)).unwrap().is_empty(),
        "a structural mutation still reconciles the product's executions"
    );

    assert_eq!(
        runtime_push,
        (
            InvalidationClass::Runtime,
            "task_doc_pointer_set".to_owned(),
            vec![seeded.task_id.clone()]
        )
    );
    assert_eq!(
        next_push(&seeded.watcher).await,
        (
            InvalidationClass::Structural,
            "work_item_updated".to_owned(),
            vec![seeded.task_id.clone()]
        )
    );
    assert_eq!(
        metrics::pushes(&state.metrics, metrics::SOURCE_MUTATION, InvalidationClass::Runtime),
        1
    );
    assert_eq!(
        metrics::pushes(&state.metrics, metrics::SOURCE_MUTATION, InvalidationClass::Structural),
        1
    );
}

#[tokio::test]
async fn a_change_to_a_prerequisite_reaches_the_dependents_product() {
    let seeded = seeded().await;
    let state = &seeded.state;
    let other = create_test_product_with_repo(&state.work_db, "Elsewhere", Some("git@example.com:r/e.git"));
    let prerequisite = state
        .work_db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(other.id.clone())
                .name("Remote prerequisite")
                .build(),
        )
        .expect("create chore");
    state
        .work_db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: seeded.task_id.clone(),
            prerequisite: prerequisite.id.clone(),
            relation: None,
        })
        .expect("add dependency");

    publish_work_invalidation(
        state,
        "session-routing",
        "req-remote",
        vec![work_product_topic(&other.id)],
        "work_item_updated",
        Some(other.id.clone()),
        vec![prerequisite.id.clone()],
    )
    .await;

    // The watcher subscribes to the dependent's product only.
    let envelope = seeded.watcher.next().await.expect("a push is queued");
    let FrontendEvent::TopicEvent {
        topic,
        event: TopicEventPayload::WorkInvalidated {
            product_id, item_ids, ..
        },
        ..
    } = envelope.payload
    else {
        panic!("expected a work invalidation");
    };
    assert_eq!(topic, seeded.topic);
    assert_eq!(product_id, Some(seeded.product_id.clone()));
    assert_eq!(item_ids, vec![prerequisite.id]);
}

#[tokio::test]
async fn deleting_a_prerequisite_reaches_the_dependents_product() {
    let seeded = seeded().await;
    let state = &seeded.state;
    let other = create_test_product_with_repo(&state.work_db, "Elsewhere", Some("git@example.com:r/e.git"));
    let prerequisite = state
        .work_db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(other.id.clone())
                .name("Remote prerequisite")
                .build(),
        )
        .expect("create chore");
    state
        .work_db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: seeded.task_id.clone(),
            prerequisite: prerequisite.id.clone(),
            relation: None,
        })
        .expect("add dependency");

    let sink = make_session_sink();
    handle_delete_work_item(
        dispatch(state, &sink, "req-delete"),
        FrontendRequest::DeleteWorkItem {
            id: prerequisite.id.clone(),
        },
    )
    .await;

    // The watcher subscribes to the dependent's product only.
    let (_, reason, item_ids) = next_push(&seeded.watcher).await;
    assert_eq!(reason, "work_item_deleted");
    assert!(item_ids.contains(&seeded.task_id), "{item_ids:?}");
}

#[tokio::test]
async fn handle_delete_work_item_records_resolved_actor() {
    let seeded = seeded().await;
    let state = &seeded.state;
    let self_pid = std::process::id() as libc::pid_t;

    let make_chore = |name: &str| {
        state
            .work_db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(seeded.product_id.clone())
                    .name(name)
                    .build(),
            )
            .expect("create chore")
    };

    // 1. Coordinator peer is recorded as "boss".
    state.set_boss_pid(self_pid);
    let boss_chore = make_chore("Deleted by coordinator");
    let sink = make_session_sink();
    let mut ctx = dispatch(state, &sink, "req-delete-boss");
    ctx.peer_pid = Some(self_pid);
    handle_delete_work_item(
        ctx,
        FrontendRequest::DeleteWorkItem {
            id: boss_chore.id.clone(),
        },
    )
    .await;
    let deleted = state
        .work_db
        .get_task_including_deleted(&boss_chore.id)
        .unwrap()
        .expect("deleted task");
    assert_eq!(deleted.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_BOSS);

    // 2. Worker peer is recorded as "engine", not "human".
    state.worker_registry.register(self_pid, "exec_delete_worker");
    let worker_chore = make_chore("Deleted by worker");
    let mut ctx = dispatch(state, &sink, "req-delete-worker");
    ctx.peer_pid = Some(self_pid);
    handle_delete_work_item(
        ctx,
        FrontendRequest::DeleteWorkItem {
            id: worker_chore.id.clone(),
        },
    )
    .await;
    let deleted = state
        .work_db
        .get_task_including_deleted(&worker_chore.id)
        .unwrap()
        .expect("deleted task");
    assert_eq!(deleted.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_ENGINE);

    // 3. Unregistered peer without boss ancestry is recorded as "human".
    state.worker_registry.unregister(self_pid);
    state.set_boss_pid(999_999);
    let human_chore = make_chore("Deleted by owner");
    let mut ctx = dispatch(state, &sink, "req-delete-human");
    ctx.peer_pid = Some(self_pid);
    handle_delete_work_item(
        ctx,
        FrontendRequest::DeleteWorkItem {
            id: human_chore.id.clone(),
        },
    )
    .await;
    let deleted = state
        .work_db
        .get_task_including_deleted(&human_chore.id)
        .unwrap()
        .expect("deleted task");
    assert_eq!(deleted.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
}

#[tokio::test]
async fn the_doc_pointer_handler_answers_and_pushes_runtime_class_without_reconciling() {
    let seeded = seeded().await;
    let sink = make_session_sink();
    let ctx = dispatch(&seeded.state, &sink, "req-set-doc");
    handle_set_task_doc_pointer(
        ctx,
        FrontendRequest::SetTaskDocPointer {
            input: SetTaskDocPointerInput {
                task_id: seeded.task_id.clone(),
                doc_path: Some("docs/routing.md".to_owned()),
                ..Default::default()
            },
        },
    )
    .await;

    sink.close();
    match sink.next().await.expect("the handler must answer").payload {
        FrontendEvent::WorkItemUpdated {
            item: WorkItem::Task(task),
        } => assert_eq!(task.id, seeded.task_id),
        other => panic!("expected WorkItemUpdated(task), got {other:?}"),
    }
    assert_eq!(
        pushed(&seeded.watcher).await,
        vec![(
            InvalidationClass::Runtime,
            "task_doc_pointer_set".to_owned(),
            vec![seeded.task_id.clone()]
        )]
    );
    assert!(
        seeded
            .state
            .work_db
            .list_executions(Some(&seeded.task_id))
            .unwrap()
            .is_empty(),
        "setting a doc pointer must not reconcile the product"
    );
}

/// Sends `patch` for the seeded task through the real handler and reports the
/// class of the push and whether the product was reconciled.
async fn update_seeded(seeded: &Seeded, patch: WorkItemPatch) -> (InvalidationClass, bool) {
    let sink = make_session_sink();
    work_items::handle_update_work_item(
        dispatch(&seeded.state, &sink, "req-update"),
        FrontendRequest::UpdateWorkItem {
            id: seeded.task_id.clone(),
            patch: Box::new(patch),
        },
    )
    .await;
    sink.close();
    match sink.next().await.expect("the handler must answer").payload {
        FrontendEvent::WorkItemUpdated {
            item: WorkItem::Task(task),
        } => assert_eq!(task.id, seeded.task_id),
        other => panic!("expected WorkItemUpdated(task), got {other:?}"),
    }
    let (class, reason, item_ids) = next_push(&seeded.watcher).await;
    assert_eq!(reason, "work_item_updated");
    assert_eq!(item_ids, vec![seeded.task_id.clone()]);
    let executions = seeded.state.work_db.list_executions(Some(&seeded.task_id)).unwrap();
    (class, !executions.is_empty())
}

#[tokio::test]
async fn a_description_edit_pushes_runtime_class_without_reconciling() {
    let seeded = seeded().await;
    let patch = WorkItemPatch::builder().description("Reworded").build();
    assert_eq!(update_seeded(&seeded, patch).await, (InvalidationClass::Runtime, false));
}

#[tokio::test]
async fn a_description_edit_reconciles_again_with_the_kill_switch_off() {
    let seeded = seeded().await;
    seeded
        .state
        .feature_flags
        .set(boss_feature_flags::DESCRIPTION_EDIT_RUNTIME_PUSH_FLAG, false)
        .unwrap();
    let patch = WorkItemPatch::builder().description("Reworded").build();
    assert_eq!(
        update_seeded(&seeded, patch).await,
        (InvalidationClass::Structural, true)
    );
}

#[tokio::test]
async fn an_edit_that_changes_more_than_the_description_stays_structural() {
    for patch in [
        WorkItemPatch::builder().name("Renamed").build(),
        WorkItemPatch::builder()
            .description("Reworded")
            .priority("high")
            .build(),
    ] {
        let seeded = seeded().await;
        assert_eq!(
            update_seeded(&seeded, patch).await,
            (InvalidationClass::Structural, true)
        );
    }
}

/// Saving the brief of a card that waits for a brief edit moves the card, so
/// the push must not claim that only text changed.
#[tokio::test]
async fn a_description_edit_that_moves_the_card_stays_structural() {
    let seeded = seeded().await;
    let question = boss_protocol::OperatorQuestion {
        text: "Run this again?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "The worker stopped.".into(),
    };
    {
        let conn = seeded.state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_brief_edit', description = 'Brief' WHERE id = ?1",
            [&seeded.task_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, answered_by, answered_at, created_at)
             VALUES (?1, ?2, ?3, 'answered', 'human', '2', '1')",
            rusqlite::params![
                format!("{}1", boss_protocol::DECLARED_INCOMPLETE_QUESTION_ID_PREFIX),
                seeded.task_id,
                serde_json::to_string(&question).unwrap()
            ],
        )
        .unwrap();
    }
    // Saving the text unchanged cancels the edit and reopens the question.
    let (class, _) = update_seeded(&seeded, WorkItemPatch::builder().description("Brief").build()).await;
    assert_eq!(class, InvalidationClass::Structural);
}

#[tokio::test]
async fn the_broker_publisher_tags_each_push_with_its_class_and_counts_it() {
    let seeded = seeded().await;
    let publisher = seeded.state.broker_publisher();

    let mut classes = Vec::new();
    publisher
        .publish_work_item_changed(&seeded.product_id, &seeded.task_id, "pr_merged")
        .await;
    classes.push(next_push(&seeded.watcher).await);
    publisher
        .publish_work_item_runtime_changed(&seeded.product_id, &seeded.task_id, "pr_poll_state_updated")
        .await;
    classes.push(next_push(&seeded.watcher).await);
    publisher
        .publish_work_item_runtime_changed(&seeded.product_id, &seeded.task_id, "dispatch_wait_changed")
        .await;
    classes.push(next_push(&seeded.watcher).await);

    let classes: Vec<_> = classes
        .iter()
        .map(|(class, reason, _)| (*class, reason.as_str()))
        .collect();
    assert_eq!(
        classes,
        vec![
            (InvalidationClass::Structural, "pr_merged"),
            (InvalidationClass::Runtime, "pr_poll_state_updated"),
            (InvalidationClass::Runtime, "dispatch_wait_changed"),
        ],
        "the plain publish is the full-board invalidation; only the runtime variant is runtime-class"
    );
    let registry = &seeded.state.metrics;
    assert_eq!(
        metrics::pushes(registry, metrics::SOURCE_EXECUTION, InvalidationClass::Structural),
        1
    );
    assert_eq!(
        metrics::pushes(registry, metrics::SOURCE_EXECUTION, InvalidationClass::Runtime),
        2
    );
    assert_eq!(metrics::full_assemblies(registry), 0, "publishing assembles nothing");
}

#[tokio::test]
async fn the_runtime_patch_handler_serves_named_cards_reports_absent_ids_and_counts_the_patch() {
    let seeded = seeded().await;
    let sink = make_session_sink();
    let ctx = dispatch(&seeded.state, &sink, "req-patch");
    handle_get_work_runtime_patch(
        ctx,
        FrontendRequest::GetWorkRuntimePatch {
            product_id: seeded.product_id.clone(),
            item_ids: vec![seeded.task_id.clone(), "task_missing".to_owned()],
        },
    )
    .await;

    sink.close();
    let envelope = sink.next().await.expect("the handler must answer");
    assert!(
        envelope.revision.is_some(),
        "the reply is stamped with the revision read before the snapshot"
    );
    match envelope.payload {
        FrontendEvent::WorkRuntimePatch {
            product_id,
            items,
            absent,
        } => {
            assert_eq!(product_id, seeded.product_id);
            assert_eq!(items.len(), 1);
            assert!(matches!(&items[0].item, WorkItem::Task(task) if task.id == seeded.task_id));
            assert_eq!(items[0].runtime.work_item_id, seeded.task_id);
            assert_eq!(absent, vec!["task_missing".to_owned()]);
        }
        other => panic!("expected WorkRuntimePatch, got {other:?}"),
    }
    let registry = &seeded.state.metrics;
    assert_eq!(metrics::runtime_patches(registry), 1);
    assert_eq!(registry.counter_value(metrics::RUNTIME_PATCH_CARDS), Some(1));
    assert_eq!(metrics::full_assemblies(registry), 0, "a patch is not a board assembly");
}

// --- Per-session coalescing --------------------------------------------------
//
// A session's outbound queue folds a pending push into the next one for the
// same topic. The class and the named cards are what the app routes its refetch
// on, so folding must not lose either.

fn invalidation_push(
    topic: &str,
    product_id: &str,
    reason: &str,
    class: InvalidationClass,
    item_ids: &[&str],
) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push(FrontendEvent::TopicEvent {
        topic: topic.to_owned(),
        revision: 1,
        origin_session_id: String::new(),
        origin_request_id: None,
        event: TopicEventPayload::WorkInvalidated {
            reason: reason.to_owned(),
            product_id: Some(product_id.to_owned()),
            item_ids: item_ids.iter().map(|id| (*id).to_owned()).collect(),
            class,
        },
    })
}

fn only_pending(queue: &mut SessionQueue) -> (InvalidationClass, String, Vec<String>) {
    assert_eq!(queue.items.len(), 1, "same-topic pushes share one queue slot");
    match queue.pop_front().expect("one pending push").payload {
        FrontendEvent::TopicEvent {
            event:
                TopicEventPayload::WorkInvalidated {
                    class,
                    reason,
                    item_ids,
                    ..
                },
            ..
        } => (class, reason, item_ids),
        other => panic!("expected a work invalidation, got {other:?}"),
    }
}

#[test]
fn a_runtime_push_folded_into_a_pending_structural_push_stays_structural() {
    // Structural first, runtime second: replacing would deliver "runtime" and
    // the app would patch a card while the board's membership had changed.
    for (first, second) in [
        (InvalidationClass::Structural, InvalidationClass::Runtime),
        (InvalidationClass::Runtime, InvalidationClass::Structural),
        (InvalidationClass::Structural, InvalidationClass::Structural),
    ] {
        let mut queue = SessionQueue::new();
        queue.enqueue(invalidation_push("work.product.p", "p", "first", first, &["task_a"]));
        assert_eq!(
            queue.enqueue(invalidation_push("work.product.p", "p", "second", second, &["task_b"])),
            EnqueueOutcome::Coalesced
        );
        let (class, reason, item_ids) = only_pending(&mut queue);
        assert_eq!(class, InvalidationClass::Structural, "{first:?} then {second:?}");
        assert_eq!(reason, "second", "the newer push's reason is kept");
        assert_eq!(item_ids, vec!["task_a", "task_b"]);
    }
}

#[test]
fn runtime_pushes_folded_together_stay_runtime_and_name_every_card_once() {
    let mut queue = SessionQueue::new();
    queue.enqueue(invalidation_push(
        "work.product.p",
        "p",
        "dispatch_claimed",
        InvalidationClass::Runtime,
        &["task_a", "task_b"],
    ));
    queue.enqueue(invalidation_push(
        "work.product.p",
        "p",
        "pr_poll_state_updated",
        InvalidationClass::Runtime,
        &["task_b", "task_c"],
    ));
    queue.enqueue(invalidation_push(
        "work.product.p",
        "p",
        "pr_poll_state_updated",
        InvalidationClass::Runtime,
        &["task_a"],
    ));
    let (class, reason, item_ids) = only_pending(&mut queue);
    assert_eq!(class, InvalidationClass::Runtime);
    assert_eq!(reason, "pr_poll_state_updated");
    assert_eq!(item_ids, vec!["task_a", "task_b", "task_c"]);
}

#[test]
fn a_fold_naming_more_cards_than_a_patch_is_worth_becomes_structural() {
    let cap = boss_protocol::MAX_RUNTIME_PATCH_ITEMS;
    let ids: Vec<String> = (0..=cap).map(|i| format!("task_{i}")).collect();
    let (head, tail) = ids.split_at(cap / 2);
    let head: Vec<&str> = head.iter().map(String::as_str).collect();
    let tail: Vec<&str> = tail.iter().map(String::as_str).collect();

    let mut queue = SessionQueue::new();
    queue.enqueue(invalidation_push(
        "work.product.p",
        "p",
        "a",
        InvalidationClass::Runtime,
        &head,
    ));
    queue.enqueue(invalidation_push(
        "work.product.p",
        "p",
        "b",
        InvalidationClass::Runtime,
        &tail,
    ));
    let (class, _, item_ids) = only_pending(&mut queue);
    assert_eq!(
        class,
        InvalidationClass::Structural,
        "{} cards exceed the cap of {cap}",
        ids.len()
    );
    assert_eq!(
        item_ids, ids,
        "promotion keeps the ids: executions consumers still use them"
    );
}

#[test]
fn a_fold_across_products_becomes_structural() {
    let mut queue = SessionQueue::new();
    queue.enqueue(invalidation_push(
        "shared",
        "p",
        "a",
        InvalidationClass::Runtime,
        &["task_a"],
    ));
    queue.enqueue(invalidation_push(
        "shared",
        "q",
        "b",
        InvalidationClass::Runtime,
        &["task_b"],
    ));
    assert_eq!(only_pending(&mut queue).0, InvalidationClass::Structural);
}

#[test]
fn a_different_kind_of_topic_event_still_replaces_the_pending_one() {
    let mut queue = SessionQueue::new();
    queue.enqueue(invalidation_push(
        "work.product.p",
        "p",
        "a",
        InvalidationClass::Runtime,
        &["task_a"],
    ));
    let resync = FrontendEventEnvelope::push(FrontendEvent::TopicEvent {
        topic: "work.product.p".to_owned(),
        revision: 2,
        origin_session_id: String::new(),
        origin_request_id: None,
        event: TopicEventPayload::ResyncRequired,
    });
    assert_eq!(queue.enqueue(resync), EnqueueOutcome::Coalesced);
    assert!(matches!(
        queue.pop_front().expect("one pending push").payload,
        FrontendEvent::TopicEvent {
            event: TopicEventPayload::ResyncRequired,
            ..
        }
    ));
}

#[tokio::test]
async fn execution_publisher_requests_the_named_pr_without_a_board_poll() {
    use boss_event_bus::{Event, EventKind, TopicFilter};
    let seeded = seeded().await;
    let mut requests = seeded
        .state
        .event_bus
        .subscribe(TopicFilter::kind(EventKind::PrReconcileRequested));
    seeded
        .state
        .publisher
        .request_pr_reconcile("https://github.com/spinyfin/mono/pull/4415")
        .await;
    assert!(
        matches!(requests.recv().await, Some(Event::PrReconcileRequested { pr_url })
        if pr_url == "https://github.com/spinyfin/mono/pull/4415")
    );
}
