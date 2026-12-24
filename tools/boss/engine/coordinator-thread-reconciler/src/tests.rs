use super::*;
use boss_engine_coordinator_chat::{
    RootExecution, SubagentSnapshot, TurnSpan, history_import::build_archived_turns_with_redaction,
};
use boss_protocol::*;
use boss_work_db::{
    CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput, CoordinatorThreadRpc,
};
use boss_work_db_fixtures::WorkDbFixtures;

mod grouping;
mod native_completions;
mod per_request;
mod work_notice_provenance;

/// One pass with no memory of earlier ones, as after an engine restart.
fn reconcile(
    db: &WorkDb,
    generation: &str,
    snapshot: &AttributionSnapshot,
    history: &[ImportedHistoryTurn],
    now: i64,
) -> Result<Changes> {
    let mut reconciler = Reconciler::default();
    reconciler.set_topic_grouping(true);
    reconciler.reconcile(db, generation, snapshot, history, now, true)
}

fn fixture() -> (tempfile::TempDir, WorkDb, Product) {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let product = product(&db, "Alpha");
    (dir, db, product)
}
fn product(db: &WorkDb, name: &str) -> Product {
    db.create_product(
        CreateProductInput::builder()
            .name(name)
            .repo_remote_url("https://github.com/example/repository")
            .build(),
    )
    .unwrap()
}
fn chore(db: &WorkDb, product: &Product, name: &str) -> Task {
    db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name(name)
            .autostart(false)
            .build(),
    )
    .unwrap()
}
fn history(
    db: &WorkDb,
    generation: &str,
    product: &Product,
    text: &str,
) -> (Vec<ImportedHistoryTurn>, AttributionSnapshot) {
    history_at(db, generation, product, text, 100)
}
fn history_at(
    db: &WorkDb,
    generation: &str,
    product: &Product,
    text: &str,
    ts_ms: u64,
) -> (Vec<ImportedHistoryTurn>, AttributionSnapshot) {
    let items = vec![CoordinatorChatItem {
        id: "prompt-1".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms,
        kind: CoordinatorChatItemKind::Message(
            CoordinatorChatMessageItem::builder()
                .role(CoordinatorChatMessageRole::Operator)
                .text(text)
                .build(),
        ),
    }];
    let turns =
        build_archived_turns_with_redaction(&format!("gen:{generation}"), &items, |item| Ok(Some(item.clone())))
            .unwrap();
    persist(db, generation, product, &turns);
    let snapshot = AttributionSnapshot {
        turns: vec![
            TurnSpan::builder()
                .turn_id("prompt-1")
                .item_ids(vec!["prompt-1".into()])
                .kind(TurnKind::Operator)
                .completed(true)
                .origin(Origin::Human)
                .build(),
        ],
        ..Default::default()
    };
    (turns, snapshot)
}
fn persist(db: &WorkDb, generation: &str, product: &Product, turns: &[ImportedHistoryTurn]) {
    let inputs = turns
        .iter()
        .map(|turn| {
            CoordinatorHistoryTurnInput::builder()
                .turn_uid(&turn.turn_uid)
                .turn_seq(turn.turn_seq as i64)
                .primary_product_id(&product.id)
                .product_source("selected_product")
                .product_ids(vec![product.id.clone()])
                .started_at_ms(turn.started_at_ms as i64)
                .ended_at_ms(turn.ended_at_ms as i64)
                .owner_excerpt(&turn.owner_excerpt)
                .reply_excerpt(&turn.reply_excerpt)
                .items(
                    turn.items
                        .iter()
                        .map(|i| {
                            CoordinatorHistoryItemInput::builder()
                                .item_uid(&i.item_uid)
                                .item_id(&i.item_id)
                                .item_seq(i.item_seq as i64)
                                .created_at_ms(i.created_at_ms as i64)
                                .item_kind(i.item_kind)
                                .item_json(serde_json::to_string(&i.item).unwrap())
                                .build()
                        })
                        .collect(),
                )
                .build()
        })
        .collect::<Vec<_>>();
    db.persist_coordinator_history_session(
        &CoordinatorHistorySessionInput::builder()
            .session_id(format!("gen:{generation}"))
            .source_key(format!("gen:{generation}"))
            .source_kind("chat_generation")
            .generation_id(generation)
            .driver("claude")
            .started_at_ms(100)
            .build(),
        &inputs,
    )
    .unwrap();
}
fn rpc(db: &WorkDb, generation: &str, snapshot: &mut AttributionSnapshot, task: &Task, started: bool, root: bool) {
    db.record_coordinator_thread_rpcs(
        generation,
        &[CoordinatorThreadRpc {
            turn_id: "prompt-1".into(),
            target_id: task.id.clone(),
            operation: "task".into(),
            started,
        }],
    )
    .unwrap();
    if root {
        snapshot.root_executions.push(
            RootExecution::builder()
                .item_id(format!("tool-{}", task.id))
                .tool_call_id(format!("tool-{}", task.id))
                .turn_id("prompt-1")
                .input(r#"{"command":"boss chore create"}"#)
                .output(&task.id)
                .build(),
        );
    }
}

#[test]
fn root_kickoff_tags_the_turn_but_background_rpc_cannot_contaminate_it() {
    let (_dir, db, p) = fixture();
    let root = chore(&db, &p, "Root work");
    let background = chore(&db, &p, "Background work");
    let (turns, mut snapshot) = history(&db, "one", &p, "Start work");
    rpc(&db, "one", &mut snapshot, &root, true, true);
    rpc(&db, "one", &mut snapshot, &background, true, false);
    let changes = reconcile(&db, "one", &snapshot, &turns, 200).unwrap();
    assert_eq!(changes.threads.len(), 1);
    assert!(changes.threads[0].links.iter().any(|l| l.target_id == root.id));
    assert!(!changes.threads[0].links.iter().any(|l| l.target_id == background.id));
    let page = db
        .fetch_coordinator_thread_history_page(None, None, Some(&changes.threads[0].id), 10)
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.item_threads, changes.tags);
}

#[test]
fn batch_anchors_survive_reopen_and_followup_promotes_only_the_named_item() {
    let (dir, db, p) = fixture();
    let first = chore(&db, &p, "First filing");
    let second = chore(&db, &p, "Second filing");
    let (turns, mut snapshot) = history(&db, "old", &p, "File chores");
    rpc(&db, "old", &mut snapshot, &first, true, true);
    rpc(&db, "old", &mut snapshot, &second, true, true);
    assert!(
        reconcile(&db, "old", &snapshot, &turns, 200)
            .unwrap()
            .threads
            .is_empty()
    );
    drop(db);
    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    let (followup, snapshot) = history(
        &db,
        "new",
        &p,
        &format!("What happened to T{}?", first.short_id.unwrap()),
    );
    let changes = reconcile(&db, "new", &snapshot, &followup, 300).unwrap();
    let thread = &changes.threads[0];
    assert_eq!(thread.creation_trigger, Trigger::Followup);
    assert!(thread.links.iter().any(|l| l.target_id == first.id));
    assert!(!thread.links.iter().any(|l| l.target_id == second.id));
    let page = db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 10)
        .unwrap();
    assert_eq!(page.items.len(), 2, "the original filing is backfilled across sessions");
}

#[test]
fn queued_single_filing_stays_latent_until_requested() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Queued work");
    let (turns, mut snapshot) = history(&db, "queue", &p, "Queue work");
    rpc(&db, "queue", &mut snapshot, &task, false, true);
    assert!(
        reconcile(&db, "queue", &snapshot, &turns, 200)
            .unwrap()
            .threads
            .is_empty()
    );
    snapshot
        .root_executions
        .push(filing(&format!("bossctl work start {}", task.id), ""));
    db.record_coordinator_thread_rpcs(
        "queue",
        &[CoordinatorThreadRpc {
            turn_id: "prompt-1".into(),
            target_id: task.id.clone(),
            operation: "start".into(),
            started: true,
        }],
    )
    .unwrap();
    assert_eq!(
        reconcile(&db, "queue", &snapshot, &turns, 201).unwrap().threads.len(),
        1
    );
}

#[test]
fn parallel_background_agents_share_a_thread_and_real_work_rehomes_ambient_selection() {
    let (_dir, db, ambient) = fixture();
    let actual = product(&db, "Beta");
    let (turns, mut snapshot) = history(&db, "agents", &ambient, "Investigate");
    for session in ["a", "b"] {
        snapshot.subagents.push(
            SubagentSnapshot::builder()
                .item_id(format!("agent-{session}"))
                .session_id(session)
                .name("Investigate cache")
                .launch_mode(LaunchMode::Background)
                .status(AgentStatus::Running)
                .launch_turn_id("prompt-1")
                .build(),
        );
    }
    snapshot.turns[0].completed = false;
    let spawned = reconcile(&db, "agents", &snapshot, &turns, 200).unwrap();
    assert_eq!(spawned.threads.len(), 1);
    assert_eq!(spawned.threads[0].links.len(), 2);
    let task = chore(&db, &actual, "Cache fix");
    rpc(&db, "agents", &mut snapshot, &task, true, true);
    snapshot.turns[0].completed = true;
    let linked = reconcile(&db, "agents", &snapshot, &turns, 210).unwrap();
    assert_eq!(linked.threads[0].id, spawned.threads[0].id);
    assert_eq!(linked.threads[0].product_ids, vec![actual.id.clone()]);
    assert_eq!(linked.threads[0].status_line, "2 agents running");
    assert!(
        db.list_coordinator_threads(Some(&ambient.id), false, None, 100)
            .unwrap()
            .is_empty()
    );
    // A later real link to the original product restores it as explicit membership.
    let companion = chore(&db, &ambient, "Rollout");
    let mut seed = linked.threads[0].clone();
    seed.links
        .push(selectors::entity(&db, &companion.id).unwrap().unwrap().link);
    let updated = db
        .reconcile_coordinator_thread(&seed, &[], "engine_work_item", false)
        .unwrap();
    assert_eq!(updated.product_ids.len(), 2);
}

#[test]
fn completion_outbox_is_durable_and_acknowledged_only_with_tagged_history() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Ship fix");
    let (turns, mut snapshot) = history(&db, "work", &p, "Start");
    rpc(&db, "work", &mut snapshot, &task, true, true);
    let thread = reconcile(&db, "work", &snapshot, &turns, 200)
        .unwrap()
        .threads
        .remove(0);
    db.update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    for _ in 0..2 {
        reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    }
    let pending = db.pending_coordinator_thread_notices().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].thread_ids, vec![thread.id.clone()]);
    let item = CoordinatorChatItem {
        id: format!("intent-notice-key-{}", pending[0].id),
        seq: 2,
        updated_seq: 2,
        ts_ms: 300,
        kind: CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
            notice_kind: CoordinatorChatNoticeKind::Info,
            text: pending[0].text.clone(),
            pre_tokens: None,
            post_tokens: None,
            trigger: None,
        }),
    };
    let notice_turns =
        build_archived_turns_with_redaction("gen:notice", &[item], |item| Ok(Some(item.clone()))).unwrap();
    persist(&db, "notice", &p, &notice_turns);
    let tags = db.archive_coordinator_thread_notices().unwrap();
    assert_eq!(tags[0].thread_ids, vec![thread.id.clone()]);
    assert!(db.pending_coordinator_thread_notices().unwrap().is_empty());
    assert_eq!(
        db.fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 10)
            .unwrap()
            .items
            .len(),
        2
    );
}

#[test]
fn a_human_question_promotes_a_latent_filing_but_gatekeeper_questions_do_not() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Queued investigation");
    let (turns, mut snapshot) = history(&db, "filing", &p, "Queue investigation");
    rpc(&db, "filing", &mut snapshot, &task, false, true);
    reconcile(&db, "filing", &snapshot, &turns, 200).unwrap();
    let question = serde_json::to_string(&OperatorQuestion {
        text: "Use a gradual rollout?".into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Choose the rollout.".into(),
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id,work_item_id,question_json,status,created_at)
        VALUES ('question',?1,?2,'pending_gatekeeper','2026-12-16')",
            [task.id.as_str(), question.as_str()],
        )
        .unwrap();
    assert!(
        reconcile_work(&db, std::slice::from_ref(&task.id), 300)
            .unwrap()
            .threads
            .is_empty()
    );
    assert!(db.pending_coordinator_thread_notices().unwrap().is_empty());
    db.connect()
        .unwrap()
        .execute("UPDATE operator_questions SET status='open' WHERE id='question'", [])
        .unwrap();
    let changed = reconcile_work(&db, std::slice::from_ref(&task.id), 301).unwrap();
    assert_eq!(changed.threads[0].creation_trigger, Trigger::Followup);
    // The filing turn's owner excerpt names the thread; the work item is only
    // the fallback.
    assert_eq!(changed.threads[0].title, "investigation");
    assert_eq!(changed.threads[0].title_source, "topic");
    assert!(changed.threads[0].status_line.starts_with("Needs attention"));
    assert_eq!(changed.tags[0].thread_ids, vec![changed.threads[0].id.clone()]);
    assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);
    reconcile_work(&db, std::slice::from_ref(&task.id), 302).unwrap();
    assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);
}

#[test]
fn peer_completion_tags_the_report_and_replay_preserves_manual_closure() {
    let (_dir, db, p) = fixture();
    let (launch, mut snapshot) = history(&db, "agents", &p, "Investigate");
    snapshot.subagents.push(
        SubagentSnapshot::builder()
            .item_id("agent")
            .session_id("child")
            .name("Investigation")
            .launch_mode(LaunchMode::Background)
            .status(AgentStatus::Completed)
            .launch_turn_id("prompt-1")
            .build(),
    );
    let thread = reconcile(&db, "agents", &snapshot, &launch, 200)
        .unwrap()
        .threads
        .remove(0);
    let (mut reports, _) = history(&db, "report", &p, "Report");
    reports[0].started_at_ms = 250;
    reports[0].items[0].item_id = "report-item".into();
    reports[0].items[0].item.id = "report-item".into();
    persist(&db, "report", &p, &reports);
    snapshot.turns = vec![
        TurnSpan::builder()
            .turn_id("report-item")
            .item_ids(vec!["report-item".into()])
            .kind(TurnKind::Autonomous)
            .completed(true)
            .origin(Origin::Peer)
            .peer_sender_session_id("child")
            .build(),
    ];
    let changes = reconcile(&db, "agents", &snapshot, &reports, 300).unwrap();
    assert_eq!(changes.tags[0].thread_ids, vec![thread.id.clone()]);
    assert_eq!(changes.threads[0].status, CoordinatorThreadStatus::Reported);
    snapshot.turns[0].origin = Some(Origin::TaskNotification);
    snapshot.turns[0].peer_sender_session_id = None;
    snapshot.turns[0].origin_detail = Some("{\"task_id\":\"child\"}".into());
    let notification = reconcile(&db, "agents", &snapshot, &reports, 301).unwrap();
    assert_eq!(notification.tags[0].thread_ids, vec![thread.id.clone()]);
    db.set_coordinator_thread_closed(&thread.id, true, 350).unwrap();
    let replay = reconcile(&db, "agents", &snapshot, &reports, 400).unwrap();
    assert_eq!(replay.threads[0].status, CoordinatorThreadStatus::Closed);
}

fn filing(command: &str, output: &str) -> RootExecution {
    RootExecution::builder()
        .item_id("tool")
        .tool_call_id("tool")
        .turn_id("prompt-1")
        .input(serde_json::json!({ "command": command }).to_string())
        .output(output)
        .build()
}

#[test]
fn equal_short_ids_in_two_products_do_not_cross_attribute() {
    let (_dir, db, alpha) = fixture();
    let beta = product(&db, "Beta");
    let root = chore(&db, &alpha, "Root work");
    let background = chore(&db, &beta, "Background work");
    assert_eq!(root.short_id, background.short_id);
    let short = root.short_id.unwrap();
    let (turns, mut snapshot) = history(&db, "one", &alpha, "Start work");
    rpc(&db, "one", &mut snapshot, &root, true, false);
    rpc(&db, "one", &mut snapshot, &background, true, false);
    for output in [
        format!("{}/T{short}", alpha.slug),
        format!("T{short}\nProduct ID: {}", alpha.id),
    ] {
        snapshot.root_executions = vec![filing("boss chore create --product alpha", &output)];
        let changes = reconcile(&db, "one", &snapshot, &turns, 200).unwrap();
        assert_eq!(changes.threads.len(), 1);
        assert!(changes.threads[0].links.iter().all(|l| l.target_id == root.id));
    }
}

#[test]
fn a_root_listing_is_not_proof_of_filing() {
    let (_dir, db, p) = fixture();
    let background = chore(&db, &p, "Background work");
    let (turns, mut snapshot) = history(&db, "one", &p, "What is queued?");
    rpc(&db, "one", &mut snapshot, &background, true, false);
    snapshot.root_executions = vec![filing("boss chore list", &background.id)];
    assert!(
        reconcile(&db, "one", &snapshot, &turns, 200)
            .unwrap()
            .threads
            .is_empty()
    );
}

#[test]
fn an_unchanged_turn_is_not_reprocessed() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Root work");
    let (turns, mut snapshot) = history(&db, "one", &p, "Start work");
    rpc(&db, "one", &mut snapshot, &task, true, true);
    let mut reconciler = Reconciler::default();
    let first = reconciler.reconcile(&db, "one", &snapshot, &turns, 200, true).unwrap();
    assert!(!first.tags.is_empty());
    let second = reconciler.reconcile(&db, "one", &snapshot, &turns, 201, true).unwrap();
    assert!(second.threads.is_empty());
    assert!(second.tags.is_empty());
}

#[test]
fn already_finished_work_is_linked_quietly_and_a_later_completion_notifies_once() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Shipped earlier");
    let (turns, mut snapshot) = history(&db, "old", &p, "Queue work");
    rpc(&db, "old", &mut snapshot, &task, false, true);
    reconcile(&db, "old", &snapshot, &turns, 200).unwrap();
    db.update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();

    let text = format!("What happened to T{}?", task.short_id.unwrap());
    // Asked well after the item finished.
    let (mention, snapshot) = history_at(&db, "new", &p, &text, 4_000_000_000_000);
    let linked = reconcile(&db, "new", &snapshot, &mention, 300).unwrap();
    assert_eq!(linked.threads.len(), 1);
    assert!(db.pending_coordinator_thread_notices().unwrap().is_empty());

    for status in ["todo", "done"] {
        db.update_work_item(&task.id, WorkItemPatch::builder().status(status).build())
            .unwrap();
        for _ in 0..2 {
            reconcile_work(&db, std::slice::from_ref(&task.id), 400).unwrap();
        }
    }
    assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);
}

#[test]
fn a_notice_arriving_mid_turn_does_not_pull_the_turn_into_its_thread() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Ship fix");
    let (turns, mut snapshot) = history(&db, "filing", &p, "Start the fix");
    rpc(&db, "filing", &mut snapshot, &task, true, true);
    let thread = reconcile(&db, "filing", &snapshot, &turns, 200)
        .unwrap()
        .threads
        .remove(0);
    db.update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    let pending = db.pending_coordinator_thread_notices().unwrap().remove(0);

    let item = |id: &str, seq: u64, kind| CoordinatorChatItem {
        id: id.into(),
        seq,
        updated_seq: seq,
        ts_ms: 300 + seq,
        kind,
    };
    let message = |role, text: &str| {
        CoordinatorChatItemKind::Message(CoordinatorChatMessageItem::builder().role(role).text(text).build())
    };
    let mut items = vec![
        item(
            "other-prompt",
            1,
            message(CoordinatorChatMessageRole::Operator, "Unrelated"),
        ),
        item(
            &format!("intent-notice-key-{}", pending.id),
            2,
            CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                notice_kind: CoordinatorChatNoticeKind::Info,
                text: pending.text.clone(),
                pre_tokens: None,
                post_tokens: None,
                trigger: None,
            }),
        ),
    ];
    let span = |completed| AttributionSnapshot {
        turns: vec![
            TurnSpan::builder()
                .turn_id("other-prompt")
                .item_ids(vec!["other-prompt".into()])
                .kind(TurnKind::Operator)
                .completed(completed)
                .origin(Origin::Human)
                .build(),
        ],
        ..Default::default()
    };
    let archive = |items: &[CoordinatorChatItem]| {
        let turns = build_archived_turns_with_redaction("gen:other", items, |item| Ok(Some(item.clone()))).unwrap();
        persist(&db, "other", &p, &turns);
        turns
    };
    let mut reconciler = Reconciler::default();
    let open = archive(&items);
    reconciler
        .reconcile(&db, "other", &span(false), &open, 400, true)
        .unwrap();
    items.push(item(
        "other-reply",
        3,
        message(CoordinatorChatMessageRole::Coordinator, "Still unrelated"),
    ));
    let done = archive(&items);
    assert_eq!(done[0].turn_uid, open[0].turn_uid);
    let changes = reconciler
        .reconcile(&db, "other", &span(true), &done, 500, true)
        .unwrap();
    assert!(
        changes
            .tags
            .iter()
            .all(|t| !done[0].items.iter().any(|i| i.item_uid == t.item_uid))
    );
    assert!(db.coordinator_turn_threads(&done[0].turn_uid).unwrap().is_empty());
    let page = db
        .fetch_coordinator_thread_history_page(None, None, Some(&thread.id), 10)
        .unwrap();
    let ids = page.items.iter().map(|i| i.item.id.as_str()).collect::<Vec<_>>();
    assert!(ids.contains(&format!("intent-notice-key-{}", pending.id).as_str()));
    assert!(!ids.iter().any(|id| id.starts_with("other-")));
}

#[test]
fn work_finished_before_its_project_thread_existed_is_quiet() {
    let (_dir, db, p) = fixture();
    let project = db
        .fixture_project(
            CreateProjectInput::builder()
                .product_id(&p.id)
                .name("Rollout")
                .autostart(false)
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    let task = db
        .fixture_task(
            CreateTaskInput::builder()
                .product_id(&p.id)
                .project_id(&project.id)
                .name("Shipped earlier")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    // The project's thread starts well after that.
    let (turns, _) = history_at(&db, "later", &p, "Plan the rest", 4_000_000_000_000);
    let seed = Thread::builder()
        .id("thr_project")
        .primary_product_id(&p.id)
        .title("Rollout")
        .primary_project_id(&project.id)
        .links(vec![Link {
            target_kind: LinkKind::Project,
            target_id: project.id.clone(),
            product_id: None,
        }])
        .creation_trigger(Trigger::WorkItem)
        .created_at(1)
        .updated_at(1)
        .last_activity_at(1)
        .build();
    db.reconcile_coordinator_thread(&seed, &[turns[0].turn_uid.clone()], "engine_turn", false)
        .unwrap();
    reconcile_work(&db, std::slice::from_ref(&task.id), 400).unwrap();
    assert!(db.pending_coordinator_thread_notices().unwrap().is_empty());
}

#[test]
fn kickoff_in_a_project_never_copies_links_between_threads() {
    // An open projectless thread keeps the new link; a closed thread that
    // already has the project hands only the new link to the open one.
    for attached_closed_in_project in [false, true] {
        let (_dir, db, p) = fixture();
        let project = db
            .fixture_project(
                CreateProjectInput::builder()
                    .product_id(&p.id)
                    .name("Rollout")
                    .autostart(false)
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let unrelated = chore(&db, &p, "Unrelated chore");
        let task = db
            .fixture_task(
                CreateTaskInput::builder()
                    .product_id(&p.id)
                    .project_id(&project.id)
                    .name("New task")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let (turns, mut snapshot) = history(&db, "one", &p, "Start the task");
        let thread = |id: &str, project_id: Option<String>, kind: LinkKind, target: &str, turns: &[String]| {
            let seed = Thread::builder()
                .id(id)
                .primary_product_id(&p.id)
                .title(id)
                .maybe_primary_project_id(project_id)
                .links(vec![Link {
                    target_kind: kind,
                    target_id: target.into(),
                    product_id: None,
                }])
                .creation_trigger(Trigger::WorkItem)
                .created_at(1)
                .updated_at(1)
                .last_activity_at(1)
                .build();
            db.reconcile_coordinator_thread(&seed, turns, "engine_turn", false)
                .unwrap();
        };
        let attached = [turns[0].turn_uid.clone()];
        let own_project = attached_closed_in_project.then(|| project.id.clone());
        thread("thr_chore", own_project, LinkKind::WorkItem, &unrelated.id, &attached);
        if attached_closed_in_project {
            db.set_coordinator_thread_closed("thr_chore", true, 2).unwrap();
        }
        thread(
            "thr_project",
            Some(project.id.clone()),
            LinkKind::Project,
            &project.id,
            &[],
        );
        rpc(&db, "one", &mut snapshot, &task, true, true);
        reconcile(&db, "one", &snapshot, &turns, 200).unwrap();

        let targets = |id: &str| {
            db.get_coordinator_thread(id)
                .unwrap()
                .unwrap()
                .links
                .into_iter()
                .map(|l| l.target_id)
                .collect::<BTreeSet<_>>()
        };
        // A linked task also links its own project, so a thread that receives
        // the new task lists the project too.
        let set = |ids: &[&String]| ids.iter().map(|id| (*id).clone()).collect::<BTreeSet<_>>();
        if attached_closed_in_project {
            assert_eq!(targets("thr_chore"), set(&[&unrelated.id, &project.id]));
            assert_eq!(targets("thr_project"), set(&[&project.id, &task.id]));
        } else {
            assert_eq!(targets("thr_chore"), set(&[&unrelated.id, &task.id, &project.id]));
            assert_eq!(targets("thr_project"), set(&[&project.id]));
        }
    }
}

#[test]
fn many_filings_in_one_project_share_one_thread_in_one_turn() {
    let (_dir, db, p) = fixture();
    let project = db
        .fixture_project(
            CreateProjectInput::builder()
                .product_id(&p.id)
                .name("Rollout")
                .autostart(false)
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    let (turns, mut snapshot) = history(&db, "one", &p, "Start the rollout");
    // Enough filings that work doubling per filing could not finish.
    let tasks = (0..32)
        .map(|index| {
            let task = db
                .fixture_task(
                    CreateTaskInput::builder()
                        .product_id(&p.id)
                        .project_id(&project.id)
                        .name(format!("Step {index}"))
                        .autostart(false)
                        .build(),
                )
                .unwrap();
            rpc(&db, "one", &mut snapshot, &task, true, true);
            task
        })
        .collect::<Vec<_>>();
    // The second pass starts from the thread the turn already has.
    for now in [200, 201] {
        let changes = reconcile(&db, "one", &snapshot, &turns, now).unwrap();
        assert_eq!(changes.threads.len(), 1);
        let threads = db.coordinator_turn_threads(&turns[0].turn_uid).unwrap();
        assert_eq!(threads.len(), 1);
        for task in &tasks {
            assert!(threads[0].links.iter().any(|l| l.target_id == task.id));
        }
    }
}

fn archive_pending(db: &WorkDb, p: &Product, generation: &str) {
    let pending = db.pending_coordinator_thread_notices().unwrap().remove(0);
    let item = CoordinatorChatItem {
        id: format!("intent-notice-key-{}", pending.id),
        seq: 2,
        updated_seq: 2,
        ts_ms: 400,
        kind: CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
            notice_kind: CoordinatorChatNoticeKind::Info,
            text: pending.text.clone(),
            pre_tokens: None,
            post_tokens: None,
            trigger: None,
        }),
    };
    let turns =
        build_archived_turns_with_redaction(&format!("gen:{generation}"), &[item], |item| Ok(Some(item.clone())))
            .unwrap();
    persist(db, generation, p, &turns);
    db.archive_coordinator_thread_notices().unwrap();
}

#[test]
fn completed_agent_does_not_block_later_work_from_reporting() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Ship with research");
    let (turns, mut snapshot) = history(&db, "one", &p, "Research and start");
    snapshot.subagents.push(
        SubagentSnapshot::builder()
            .item_id("agent")
            .session_id("child")
            .name("Research")
            .launch_mode(LaunchMode::Background)
            .status(AgentStatus::Running)
            .launch_turn_id("prompt-1")
            .build(),
    );
    snapshot.turns[0].completed = false;
    let spawned = reconcile(&db, "one", &snapshot, &turns, 200).unwrap();
    assert_eq!(spawned.threads[0].status_line, "Agent running · Research");
    rpc(&db, "one", &mut snapshot, &task, true, true);
    snapshot.turns[0].completed = true;
    snapshot.subagents[0].status = AgentStatus::Completed;
    let after_agent = reconcile(&db, "one", &snapshot, &turns, 210).unwrap();
    assert_eq!(after_agent.threads[0].status, CoordinatorThreadStatus::Active);
    assert!(
        !db.coordinator_thread_has_live_agents(&after_agent.threads[0].id)
            .unwrap()
    );
    db.update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    let finished = reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);
    archive_pending(&db, &p, "done-notice");
    let reported = reconcile_work(&db, std::slice::from_ref(&task.id), 301).unwrap();
    let thread = reported
        .threads
        .into_iter()
        .chain(finished.threads)
        .find(|t| t.id == after_agent.threads[0].id)
        .unwrap();
    assert_eq!(thread.status, CoordinatorThreadStatus::Reported);
}

#[test]
fn ended_generation_clears_running_agent_caption() {
    let (_dir, db, p) = fixture();
    let (turns, mut snapshot) = history(&db, "old", &p, "Investigate");
    snapshot.subagents.push(
        SubagentSnapshot::builder()
            .item_id("agent")
            .session_id("child")
            .name("Investigate cache")
            .launch_mode(LaunchMode::Background)
            .status(AgentStatus::Running)
            .launch_turn_id("prompt-1")
            .build(),
    );
    snapshot.turns[0].completed = false;
    let spawned = reconcile(&db, "old", &snapshot, &turns, 200).unwrap();
    assert_eq!(spawned.threads[0].status_line, "Agent running · Investigate cache");
    db.mark_coordinator_history_session_ended("old", 300).unwrap();
    let cleared = db
        .clear_coordinator_thread_agent_activity_for_generation("old", 300)
        .unwrap();
    assert!(!db.coordinator_thread_has_live_agents(&spawned.threads[0].id).unwrap());
    assert!(!cleared[0].status_line.contains("Agent running"));
    let (next, snapshot) = history(&db, "new", &p, "Continue");
    let later = reconcile(&db, "new", &snapshot, &next, 400).unwrap();
    assert!(
        later
            .threads
            .iter()
            .all(|thread| !thread.status_line.contains("Agent running"))
    );
}

#[test]
fn deleted_work_emits_a_notice_and_reports_the_thread() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Ship fix");
    let (turns, mut snapshot) = history(&db, "work", &p, "Start");
    rpc(&db, "work", &mut snapshot, &task, true, true);
    let thread = reconcile(&db, "work", &snapshot, &turns, 200)
        .unwrap()
        .threads
        .remove(0);
    db.delete_work_item(&task.id).unwrap();
    reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    let pending = db.pending_coordinator_thread_notices().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].text.contains("was deleted"));
    archive_pending(&db, &p, "deleted-notice");
    let reported = reconcile_work(&db, std::slice::from_ref(&task.id), 301).unwrap();
    assert_eq!(reported.threads[0].id, thread.id);
    assert_eq!(reported.threads[0].status, CoordinatorThreadStatus::Reported);
    assert_eq!(reported.threads[0].status_line, "Deleted");
}

#[test]
fn done_then_archived_notifies_once_and_direct_archive_is_worded_apart() {
    let (_dir, db, p) = fixture();
    let finished = chore(&db, &p, "Shipped");
    let cancelled = chore(&db, &p, "Cancelled");
    let (turns, mut snapshot) = history(&db, "work", &p, "Start");
    for task in [&finished, &cancelled] {
        db.record_coordinator_thread_rpcs(
            "work",
            &[CoordinatorThreadRpc {
                turn_id: "prompt-1".into(),
                target_id: task.id.clone(),
                operation: "start".into(),
                started: true,
            }],
        )
        .unwrap();
        snapshot.root_executions.push(
            RootExecution::builder()
                .item_id(format!("tool-{}", task.id))
                .tool_call_id(format!("tool-{}", task.id))
                .turn_id("prompt-1")
                .input(r#"{"command":"bossctl work start"}"#)
                .output(&task.id)
                .build(),
        );
    }
    reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
    db.update_work_item(&finished.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    reconcile_work(&db, std::slice::from_ref(&finished.id), 300).unwrap();
    let first = db.pending_coordinator_thread_notices().unwrap();
    assert_eq!(first.len(), 1);
    assert!(first[0].text.contains("finished"));
    db.update_work_item(&finished.id, WorkItemPatch::builder().status("archived").build())
        .unwrap();
    reconcile_work(&db, std::slice::from_ref(&finished.id), 301).unwrap();
    assert_eq!(db.pending_coordinator_thread_notices().unwrap().len(), 1);
    db.update_work_item(&cancelled.id, WorkItemPatch::builder().status("archived").build())
        .unwrap();
    reconcile_work(&db, std::slice::from_ref(&cancelled.id), 302).unwrap();
    let pending = db.pending_coordinator_thread_notices().unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|n| n.text.contains("was archived")));
}

#[test]
fn unrelated_starts_in_one_turn_keep_separate_threads() {
    let (_dir, db, p) = fixture();
    let first = chore(&db, &p, "Alpha work");
    let second = chore(&db, &p, "Beta work");
    let (turns, mut snapshot) = history(&db, "one", &p, "Start both");
    for task in [&first, &second] {
        db.record_coordinator_thread_rpcs(
            "one",
            &[CoordinatorThreadRpc {
                turn_id: "prompt-1".into(),
                target_id: task.id.clone(),
                operation: "start".into(),
                started: true,
            }],
        )
        .unwrap();
        snapshot.root_executions.push(
            RootExecution::builder()
                .item_id(format!("tool-{}", task.id))
                .tool_call_id(format!("tool-{}", task.id))
                .turn_id("prompt-1")
                .input(r#"{"command":"bossctl work start"}"#)
                .output(&task.id)
                .build(),
        );
    }
    let changes = reconcile(&db, "one", &snapshot, &turns, 200).unwrap();
    assert_eq!(changes.threads.len(), 2);
    // Replaying the turn must not merge the threads its own kickoffs created.
    reconcile(&db, "one", &snapshot, &turns, 201).unwrap();
    for thread in &changes.threads {
        let saved = db.get_coordinator_thread(&thread.id).unwrap().unwrap();
        let work = saved
            .links
            .iter()
            .filter(|l| l.target_kind == LinkKind::WorkItem)
            .count();
        assert_eq!(work, 1, "replay cross-linked {}", saved.id);
    }
    let targets = changes
        .threads
        .iter()
        .map(|thread| {
            thread
                .links
                .iter()
                .filter(|l| l.target_kind == LinkKind::WorkItem)
                .map(|l| l.target_id.clone())
                .collect::<BTreeSet<_>>()
        })
        .collect::<Vec<_>>();
    assert!(
        targets
            .iter()
            .any(|ids| ids.contains(&first.id) && !ids.contains(&second.id))
    );
    assert!(
        targets
            .iter()
            .any(|ids| ids.contains(&second.id) && !ids.contains(&first.id))
    );
}

#[test]
fn unlinked_work_does_not_need_reconciliation_when_the_outbox_is_empty() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Untracked");
    assert!(
        !db.coordinator_work_reconciliation_needed(std::slice::from_ref(&task.id))
            .unwrap()
    );
    assert!(db.archive_coordinator_thread_notices().unwrap().is_empty());
}

fn open_question(db: &WorkDb, task: &Task) {
    let question = serde_json::to_string(&OperatorQuestion {
        text: "Use a gradual rollout?".into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Choose the rollout.".into(),
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id,work_item_id,question_json,status,created_at)
             VALUES ('question',?1,?2,'open','2026-12-16')",
            [task.id.as_str(), question.as_str()],
        )
        .unwrap();
}

#[test]
fn an_open_question_on_latent_work_passes_the_reconciliation_gate() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Queued investigation");
    let (turns, mut snapshot) = history(&db, "filing", &p, "Queue investigation");
    rpc(&db, "filing", &mut snapshot, &task, false, true);
    reconcile(&db, "filing", &snapshot, &turns, 200).unwrap();
    assert!(
        !db.coordinator_work_reconciliation_needed(std::slice::from_ref(&task.id))
            .unwrap()
    );
    open_question(&db, &task);
    assert!(
        db.coordinator_work_reconciliation_needed(std::slice::from_ref(&task.id))
            .unwrap()
    );
}

#[test]
fn already_recorded_legacy_completions_are_not_announced_again() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Shipped");
    let (turns, mut snapshot) = history(&db, "work", &p, "Start");
    rpc(&db, "work", &mut snapshot, &task, true, true);
    reconcile(&db, "work", &snapshot, &turns, 200).unwrap();
    db.update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO coordinator_thread_work_states VALUES (?1,'done',1)
             ON CONFLICT(target_id) DO UPDATE SET state='done'",
            [format!("work:{}", task.id)],
        )
        .unwrap();
    reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    assert!(db.pending_coordinator_thread_notices().unwrap().is_empty());
}

fn running_agent_thread(db: &WorkDb, p: &Product) -> CoordinatorThreadSummary {
    let (turns, mut snapshot) = history(db, "old", p, "Investigate");
    snapshot.subagents.push(
        SubagentSnapshot::builder()
            .item_id("agent")
            .session_id("child")
            .name("Investigate cache")
            .launch_mode(LaunchMode::Background)
            .status(AgentStatus::Running)
            .launch_turn_id("prompt-1")
            .build(),
    );
    snapshot.turns[0].completed = false;
    reconcile(db, "old", &snapshot, &turns, 200).unwrap().threads.remove(0)
}

#[test]
fn ended_generation_leaves_a_thread_that_gained_a_newer_agent() {
    let (_dir, db, p) = fixture();
    let thread = running_agent_thread(&db, &p);
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO coordinator_thread_links (thread_id,target_kind,target_id,created_at)
             VALUES (?1,'subagent','new:child',300)",
            [thread.id.as_str()],
        )
        .unwrap();
    assert!(
        db.clear_coordinator_thread_agent_activity_for_generation("old", 400)
            .unwrap()
            .is_empty()
    );
    assert!(db.coordinator_thread_has_live_agents(&thread.id).unwrap());
}

#[test]
fn ended_generation_keeps_a_reported_caption() {
    let (_dir, db, p) = fixture();
    let (launch, mut snapshot) = history(&db, "agents", &p, "Investigate");
    snapshot.subagents.push(
        SubagentSnapshot::builder()
            .item_id("agent")
            .session_id("child")
            .name("Investigation")
            .launch_mode(LaunchMode::Background)
            .status(AgentStatus::Completed)
            .launch_turn_id("prompt-1")
            .build(),
    );
    let thread = reconcile(&db, "agents", &snapshot, &launch, 200)
        .unwrap()
        .threads
        .remove(0);
    let (mut reports, _) = history(&db, "report", &p, "Report");
    reports[0].started_at_ms = 250;
    reports[0].items[0].item_id = "report-item".into();
    reports[0].items[0].item.id = "report-item".into();
    persist(&db, "report", &p, &reports);
    snapshot.turns = vec![
        TurnSpan::builder()
            .turn_id("report-item")
            .item_ids(vec!["report-item".into()])
            .kind(TurnKind::Autonomous)
            .completed(true)
            .origin(Origin::Peer)
            .peer_sender_session_id("child")
            .build(),
    ];
    reconcile(&db, "agents", &snapshot, &reports, 300).unwrap();
    let caption = |db: &WorkDb| db.get_coordinator_thread(&thread.id).unwrap().unwrap().status_line;
    assert_eq!(caption(&db), "Result reported in chat");
    assert!(
        db.clear_coordinator_thread_agent_activity_for_generation("agents", 500)
            .unwrap()
            .is_empty()
    );
    assert_eq!(caption(&db), "Result reported in chat");
}

#[test]
fn a_work_item_question_falls_back_to_the_item_name_when_the_anchor_has_no_topic() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Queued investigation");
    let (turns, mut snapshot) = history(&db, "filing", &p, "ok");
    rpc(&db, "filing", &mut snapshot, &task, false, true);
    reconcile(&db, "filing", &snapshot, &turns, 200).unwrap();
    open_question(&db, &task);
    let changed = reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    assert_eq!(changed.threads[0].title, "Queued investigation");
    assert_eq!(changed.threads[0].title_source, "seed");
}

#[test]
fn work_item_question_names_use_the_full_anchor_operator_line() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Queued investigation");
    let (turns, mut snapshot) = history(
        &db,
        "filing",
        &p,
        "Investigate the cache\nA second line that must not join the name",
    );
    rpc(&db, "filing", &mut snapshot, &task, false, true);
    reconcile(&db, "filing", &snapshot, &turns, 200).unwrap();
    open_question(&db, &task);
    let changed = reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    assert_eq!(changed.threads[0].title, "cache");
    assert_eq!(changed.threads[0].title_source, "topic");
}

#[test]
fn work_item_question_names_are_not_cut_at_the_owner_excerpt_cap() {
    let (_dir, db, p) = fixture();
    let task = chore(&db, &p, "Queued investigation");
    let owner = format!("Cache\n{}", "x".repeat(500));
    let (turns, mut snapshot) = history(&db, "filing", &p, &owner);
    assert!(turns[0].owner_excerpt.chars().count() <= 400);
    rpc(&db, "filing", &mut snapshot, &task, false, true);
    reconcile(&db, "filing", &snapshot, &turns, 200).unwrap();
    open_question(&db, &task);
    let changed = reconcile_work(&db, std::slice::from_ref(&task.id), 300).unwrap();
    assert_eq!(changed.threads[0].title, "Cache");
    assert_eq!(changed.threads[0].title_source, "topic");
}
