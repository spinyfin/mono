use super::*;
use boss_work_db::WorkDbTestCreators;

async fn fetch(state: &TestServer, sink: &Arc<SessionSink>, product: &str, delta: bool) -> FrontendEvent {
    fetch_with_db(state, sink, product, delta, state.work_db.clone()).await
}

async fn fetch_with_db(
    state: &TestServer,
    sink: &Arc<SessionSink>,
    product: &str,
    delta: bool,
    db: Arc<boss_work_db::WorkDb>,
) -> FrontendEvent {
    let id = send_fetch(state, sink, product, delta, db).await;
    let reply = sink.next().await.unwrap();
    assert_eq!(reply.request_id.as_deref(), Some(id.as_str()));
    reply.payload
}

async fn send_fetch(
    state: &TestServer,
    sink: &Arc<SessionSink>,
    product: &str,
    delta: bool,
    db: Arc<boss_work_db::WorkDb>,
) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = format!("fetch-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let ctx = {
        let mut ctx = state.dispatch_ctx(sink, "board", &id);
        ctx.work_db = db;
        ctx
    };
    route(
        ctx,
        FrontendRequest::GetWorkTree {
            product_id: product.into(),
            fetch_seq: None,
            delta,
            done_sections: None,
        },
    )
    .await;
    id
}

fn update(event: FrontendEvent) -> boss_protocol::work_tree_delta::WorkTreeUpdate {
    let FrontendEvent::WorkTreeUpdate { update } = event else {
        panic!("expected update")
    };
    update
}

#[tokio::test]
async fn standalone_attention_reads_do_not_acquire_the_writer_connection() {
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "reader");
    let task = boss_engine_runtime::test_support::create_test_chore(&state.work_db, &product.id, "read filter");
    state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert!(
        state
            .record_selected_product("session-app", Some(product.id.clone()))
            .await
    );
    let reader = Arc::new(state.work_db.reader().unwrap());
    let worker_state = state.clone();
    let selector = boss_protocol::short_id_wire_form(task.short_id.unwrap());
    let writer = state.work_db.connect().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        tokio::runtime::Runtime::new().unwrap().block_on(async move {
            let sink = make_session_sink();
            for request in [
                FrontendRequest::ListAttentionItemsForWorkItem {
                    work_item_id: selector.clone(),
                },
                FrontendRequest::ListAttentionGroups {
                    product_id: product.id,
                    project_id: None,
                    task_id: Some(selector),
                    kind: None,
                    state: None,
                },
            ] {
                let ctx = {
                    let mut ctx = worker_state.dispatch_ctx(&sink, "attention reader", "read");
                    ctx.work_db = reader.clone();
                    ctx
                };
                match request {
                    req @ FrontendRequest::ListAttentionItemsForWorkItem { .. } => route(ctx, req).await,
                    req => route(ctx, req).await,
                }
                let response = sink.next().await.unwrap().payload;
                assert!(matches!(
                    response,
                    FrontendEvent::AttentionItemsForWorkItemList { .. } | FrontendEvent::AttentionGroupsList { .. }
                ));
            }
            tx.send(()).unwrap();
        });
    });
    let result = rx.recv_timeout(Duration::from_secs(5));
    // Release even on failure so a regression cannot leave a deadlocked thread.
    drop(writer);
    worker.join().unwrap();
    result.expect("attention reads must finish while the writer is held");
}

#[tokio::test]
async fn work_tree_attention_snapshots_and_deltas_follow_create_and_dismiss() {
    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product_named(db, "attention tree");
    let other = boss_engine_runtime::test_support::create_test_product_named(db, "other");
    let task = boss_engine_runtime::test_support::create_test_chore(db, &product.id, "attention task");
    let sink = make_session_sink();
    let first = update(fetch(&state, &sink, &product.id, true).await);
    for field in ["attention_items", "attention_groups", "attention_members"] {
        assert_eq!(first.changes[field], serde_json::json!([]));
    }
    db.upsert_external_tracker_attention(&product.id, "external_tracker_auth_failed", "Auth", "Reconnect")
        .unwrap();
    db.upsert_external_tracker_attention(&other.id, "external_tracker_auth_failed", "Other", "Other")
        .unwrap();
    let (member, group) = db
        .create_attention(
            boss_protocol::CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&task.id)
                .source_kind("task_transcript")
                .source_task_id(&task.id)
                .proposed_name("Follow up")
                .proposed_description("Do the followup")
                .build(),
        )
        .unwrap();
    let created = update(fetch(&state, &sink, &product.id, true).await);
    assert_eq!(created.base_sequence, Some(first.sequence));
    assert_eq!(
        created.changes["attention_items"]["upserts"].as_array().unwrap().len(),
        1
    );
    assert_eq!(created.changes["attention_groups"]["upserts"][0]["id"], group.id);
    assert_eq!(created.changes["attention_members"]["upserts"][0]["id"], member.id);

    let FrontendEvent::WorkTree {
        attention_items,
        attention_groups,
        attention_members,
        ..
    } = fetch(&state, &sink, &product.id, false).await
    else {
        panic!("full tree")
    };
    assert_eq!(
        serde_json::to_value(&attention_items).unwrap(),
        serde_json::to_value(db.list_attention_items_for_work_item(&product.id).unwrap()).unwrap()
    );
    assert_eq!(attention_groups[0].id, group.id);
    assert_eq!(attention_members[0].id, member.id);
    update(fetch(&state, &sink, &product.id, true).await);
    db.dismiss_attention(&group.id, None).unwrap();
    db.resolve_external_tracker_attention(&product.id, "external_tracker_auth_failed")
        .unwrap();
    let dismissed = update(fetch(&state, &sink, &product.id, true).await);
    assert_eq!(dismissed.changes["attention_groups"]["order"], serde_json::json!([]));
    assert_eq!(dismissed.changes["attention_members"]["order"], serde_json::json!([]));
    assert_eq!(dismissed.changes["attention_items"]["upserts"][0]["status"], "resolved");
    assert_eq!(
        update(fetch(&state, &sink, &product.id, true).await).changes,
        serde_json::json!({})
    );
}

fn claim_planner_run(db: &boss_work_db::WorkDb, product_id: &str, project_id: &str) -> boss_protocol::PlannerRun {
    db.claim_planner_run(boss_work_db::ClaimPlannerRunInput {
        project_id,
        product_id,
        design_task_id: None,
        caller: "operator",
    })
    .unwrap()
    .expect("claim planner run")
}

fn settle_planner_run(db: &boss_work_db::WorkDb, run_id: &str, outcome: &str) {
    db.update_planner_run(
        run_id,
        boss_work_db::PlannerRunPatch::builder().outcome(outcome).build(),
    )
    .unwrap();
}

#[tokio::test]
async fn work_tree_carries_latest_settled_planner_run_per_project_and_follows_transitions() {
    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product_named(db, "planner tree");
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Planned")
                .goal("plan it")
                .build(),
        )
        .unwrap();
    let sink = make_session_sink();
    let first = update(fetch(&state, &sink, &product.id, true).await);
    assert_eq!(first.changes["planner_runs"], serde_json::json!([]));

    // A still-running run is not part of the tree summary; the in-flight
    // state comes from the background-work snapshot.
    let run = claim_planner_run(db, &product.id, &project.id);
    assert_eq!(
        update(fetch(&state, &sink, &product.id, true).await).changes,
        serde_json::json!({})
    );

    // running -> staged adds the summary as a keyed upsert.
    settle_planner_run(db, &run.id, boss_protocol::PLANNER_OUTCOME_STAGED);
    let staged = update(fetch(&state, &sink, &product.id, true).await);
    let upserts = &staged.changes["planner_runs"]["upserts"];
    assert_eq!(upserts.as_array().unwrap().len(), 1);
    assert_eq!(upserts[0]["project_id"], project.id);
    assert_eq!(upserts[0]["run_id"], run.id);
    assert_eq!(upserts[0]["outcome"], boss_protocol::PLANNER_OUTCOME_STAGED);
    assert!(upserts[0].get("raw_output").is_none() && upserts[0].get("result_summary").is_none());
    assert_eq!(staged.changes["planner_runs"]["order"], serde_json::json!([project.id]));

    // The full tree carries the same summary.
    let FrontendEvent::WorkTree { planner_runs, .. } = fetch(&state, &sink, &product.id, false).await else {
        panic!("full tree")
    };
    assert_eq!(planner_runs.len(), 1);
    assert_eq!(planner_runs[0].run_id, run.id);
    update(fetch(&state, &sink, &product.id, true).await);

    // staged -> applied changes the existing record in place (no reorder).
    settle_planner_run(db, &run.id, boss_protocol::PLANNER_OUTCOME_APPLIED);
    let applied = update(fetch(&state, &sink, &product.id, true).await);
    assert_eq!(
        applied.changes["planner_runs"]["upserts"][0]["outcome"],
        boss_protocol::PLANNER_OUTCOME_APPLIED
    );
    assert!(applied.changes["planner_runs"].get("order").is_none());

    // Undo deletes the row: the summary is tombstoned.
    assert!(db.delete_planner_run(&run.id).unwrap());
    let undone = update(fetch(&state, &sink, &product.id, true).await);
    assert_eq!(undone.changes["planner_runs"]["order"], serde_json::json!([]));
}

/// Every operator-driven planner-run transition (staged -> applied via
/// release, row deletion via unpopulate) must reach tree subscribers as a
/// product-topic invalidation, because the tree is the only source of the
/// board's planner affordance.
#[tokio::test]
async fn release_and_unpopulate_invalidate_the_product_work_topic() {
    let (state, _dir) = test_server_state();
    let db = state.work_db.clone();
    let product = boss_engine_runtime::test_support::create_test_product_named(&db, "planner invalidation");
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Planned")
                .goal("plan it")
                .build(),
        )
        .unwrap();
    let run = claim_planner_run(&db, &product.id, &project.id);
    settle_planner_run(&db, &run.id, boss_protocol::PLANNER_OUTCOME_STAGED);

    let sink = make_session_sink();
    state.topic_broker.register_session("s1", sink.clone()).await;
    state
        .topic_broker
        .subscribe("s1", &[boss_protocol::work_product_topic(&product.id)])
        .await;
    let dispatch = |request_id: &str| {
        let mut ctx = state.dispatch_ctx(&sink, "s1", request_id);
        ctx.work_db = db.clone();
        ctx
    };
    let next_invalidation_reason = || async {
        match sink.next().await.expect("topic push").payload {
            FrontendEvent::TopicEvent {
                event: boss_protocol::TopicEventPayload::WorkInvalidated { reason, product_id, .. },
                ..
            } => {
                assert_eq!(product_id.as_deref(), Some(product.id.as_str()));
                reason
            }
            other => panic!("expected a WorkInvalidated push, got {other:?}"),
        }
    };

    route(
        dispatch("release"),
        FrontendRequest::ReleaseProject {
            project_id: project.id.clone(),
        },
    )
    .await;
    assert_eq!(next_invalidation_reason().await, "project_released");
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::ReleaseProjectResult { .. }
    ));

    route(
        dispatch("unpopulate"),
        FrontendRequest::UnpopulateProject {
            project_id: project.id.clone(),
            run_id: run.id.clone(),
        },
    )
    .await;
    assert_eq!(next_invalidation_reason().await, "project_unpopulated");
}

#[tokio::test]
async fn unpopulate_project_records_resolved_actor() {
    let (state, _dir) = test_server_state();
    let db = state.work_db.clone();
    let self_pid = std::process::id() as libc::pid_t;
    let product = boss_engine_runtime::test_support::create_test_product_named(&db, "unpopulate actor");
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Planned")
                .goal("plan it")
                .build(),
        )
        .unwrap();
    let sink = make_session_sink();

    let stage_task = |run_name: &str, task_name: &str| {
        let run = claim_planner_run(&db, &product.id, &project.id);
        settle_planner_run(&db, &run.id, boss_protocol::PLANNER_OUTCOME_STAGED);
        let task = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(product.id.clone())
                    .name(format!("{run_name}: {task_name}"))
                    .build(),
            )
            .expect("create chore");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET project_id = ?1, planner_run_id = ?2 WHERE id = ?3",
                rusqlite::params![project.id, run.id, task.id],
            )
            .expect("tag task with planner run");
        (run, task)
    };

    // 1. Coordinator peer is recorded as "boss".
    state.set_boss_pid(self_pid);
    let (boss_run, boss_task) = stage_task("boss", "Unpopulated by coordinator");
    let mut ctx = state.dispatch_ctx(&sink, "s1", "unpopulate-boss");
    ctx.work_db = db.clone();
    ctx.peer_pid = Some(self_pid);
    route(
        ctx,
        FrontendRequest::UnpopulateProject {
            project_id: project.id.clone(),
            run_id: boss_run.id.clone(),
        },
    )
    .await;
    let deleted = db
        .get_task_including_deleted(&boss_task.id)
        .unwrap()
        .expect("deleted task");
    assert_eq!(deleted.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_BOSS);

    // 2. Worker peer is recorded as "engine", not "human".
    state.worker_registry.register(self_pid, "exec_unpopulate_worker");
    let (worker_run, worker_task) = stage_task("worker", "Unpopulated by worker");
    let mut ctx = state.dispatch_ctx(&sink, "s1", "unpopulate-worker");
    ctx.work_db = db.clone();
    ctx.peer_pid = Some(self_pid);
    route(
        ctx,
        FrontendRequest::UnpopulateProject {
            project_id: project.id.clone(),
            run_id: worker_run.id.clone(),
        },
    )
    .await;
    let deleted = db
        .get_task_including_deleted(&worker_task.id)
        .unwrap()
        .expect("deleted task");
    assert_eq!(deleted.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_ENGINE);

    // 3. Unregistered peer without boss ancestry is recorded as "human".
    state.worker_registry.unregister(self_pid);
    state.set_boss_pid(999_999);
    let (human_run, human_task) = stage_task("human", "Unpopulated by owner");
    let mut ctx = state.dispatch_ctx(&sink, "s1", "unpopulate-human");
    ctx.work_db = db.clone();
    ctx.peer_pid = Some(self_pid);
    route(
        ctx,
        FrontendRequest::UnpopulateProject {
            project_id: project.id.clone(),
            run_id: human_run.id.clone(),
        },
    )
    .await;
    let deleted = db
        .get_task_including_deleted(&human_task.id)
        .unwrap()
        .expect("deleted task");
    assert_eq!(deleted.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
}

#[test]
fn same_product_reads_preserve_freshness_and_delta_sequence() {
    overlapping_reads(false);
}

#[test]
fn slow_board_read_does_not_block_a_different_product_on_the_same_session() {
    overlapping_reads(true);
}

fn overlapping_reads(other_product: bool) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "concurrent");
    for i in 0..64 {
        boss_engine_runtime::test_support::create_test_chore(&state.work_db, &product.id, format!("fixture-{i}"));
    }
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET name = 'before'", [])
        .unwrap();
    let other = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "other");
    let sink = make_session_sink();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = attempts.clone();
    let slow_db = Arc::new(state.work_db.reader().unwrap());
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut first = true;
    slow_db
        .connect()
        .unwrap()
        .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
            if matches!(
                ctx.action,
                rusqlite::hooks::AuthAction::Transaction {
                    operation: rusqlite::hooks::TransactionOperation::Begin
                }
            ) {
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if first
                && matches!(
                    ctx.action,
                    rusqlite::hooks::AuthAction::Read {
                        table_name: "projects",
                        ..
                    }
                )
            {
                first = false;
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            rusqlite::hooks::Authorization::Allow
        }));
    let reader_state = state.clone();
    let reader_sink = sink.clone();
    let product_id = product.id.clone();
    let reader = std::thread::spawn(move || {
        tokio::runtime::Runtime::new().unwrap().block_on(send_fetch(
            &reader_state,
            &reader_sink,
            &product_id,
            true,
            slow_db,
        ))
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET name = 'after'", [])
        .unwrap();
    let fast_db = Arc::new(state.work_db.reader().unwrap());
    if other_product {
        // Preserve the overtaking guarantee for independent keys, including
        // repeated delta updates while the first product remains blocked.
        let fast = update(runtime.block_on(fetch_with_db(&state, &sink, &other.id, true, fast_db)));
        assert!(fast.base_sequence.is_none());
        let mut last = fast.sequence;
        for _ in 0..8 {
            let next = update(runtime.block_on(fetch(&state, &sink, &other.id, true)));
            assert_eq!(next.base_sequence, Some(last));
            assert_eq!(next.changes, serde_json::json!({}));
            last = next.sequence;
        }
        release_tx.send(()).unwrap();
        let id = reader.join().unwrap();
        let reply = runtime.block_on(sink.next()).unwrap();
        assert_eq!(reply.request_id.as_deref(), Some(id.as_str()));
        let slow = update(reply.payload);
        assert!(slow.base_sequence.is_none());
        assert_eq!(slow.changes["chores"][0]["name"], "before");
    } else {
        let (fast_state, fast_sink, product_id) = (state.clone(), sink.clone(), product.id.clone());
        let fast = std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(send_fetch(
                &fast_state,
                &fast_sink,
                &product_id,
                true,
                fast_db,
            ))
        });
        release_tx.send(()).unwrap();
        let old_id = reader.join().unwrap();
        let new_id = fast.join().unwrap();
        let first = runtime.block_on(sink.next()).unwrap();
        let second = runtime.block_on(sink.next()).unwrap();
        assert_ne!(first.request_id, second.request_id);
        assert!([old_id.as_str(), new_id.as_str()].contains(&first.request_id.as_deref().unwrap()));
        assert!([old_id.as_str(), new_id.as_str()].contains(&second.request_id.as_deref().unwrap()));
        let first_update = update(first.payload);
        let second_update = update(second.payload);
        assert!(first_update.base_sequence.is_none());
        assert_eq!(second_update.base_sequence, Some(first_update.sequence));
        assert!(second_update.sequence > first_update.sequence);
        if first.request_id.as_deref() == Some(new_id.as_str()) {
            // Newer scan enqueued first: the delayed older reply must reuse
            // that snapshot, never roll the board back.
            assert_eq!(first_update.changes["chores"][0]["name"], "after");
            assert_eq!(second_update.changes, serde_json::json!({}));
        } else {
            assert_eq!(first_update.changes["chores"][0]["name"], "before");
            let changed = second_update.changes["chores"]["upserts"].as_array().unwrap();
            assert_eq!(changed.len(), 64);
            assert!(changed.iter().all(|row| row["name"] == "after"));
        }
        assert_eq!(
            update(runtime.block_on(fetch(&state, &sink, &product.id, true))).changes,
            serde_json::json!({}),
            "the session must retain the fresh board"
        );
    }
    assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn work_tree_delta_handler_moves_deletes_and_recovers_full_snapshots() {
    let (state, _dir) = test_server_state();
    let first = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "first");
    let second = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "second");
    let task = boss_engine_runtime::test_support::create_test_chore(&state.work_db, &first.id, "moving");
    let sink = make_session_sink();
    let snapshot = update(fetch(&state, &sink, &first.id, true).await);
    assert!(snapshot.base_sequence.is_none());
    assert_eq!(
        snapshot.changes,
        serde_json::to_value(state.work_db.get_work_tree(&first.id).unwrap()).unwrap()
    );
    // Unrelated topic revisions do not create gaps in the board base.
    state.bump_work_revision();
    state.bump_work_revision();
    let unchanged = update(fetch(&state, &sink, &first.id, true).await);
    assert_eq!(unchanged.base_sequence, Some(snapshot.sequence));
    assert_eq!(unchanged.changes, serde_json::json!({}));
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET product_id = ?1 WHERE id = ?2", [&second.id, &task.id])
        .unwrap();
    let removed = update(fetch(&state, &sink, &first.id, true).await);
    assert_eq!(removed.changes["chores"]["order"], serde_json::json!([]));
    assert_eq!(removed.changes["task_runtimes"]["order"], serde_json::json!([]));
    let moved = update(fetch(&state, &sink, &second.id, true).await);
    assert!(moved.base_sequence.is_none());
    assert_eq!(moved.changes["chores"][0]["id"], task.id);
    state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET deleted_at = '1' WHERE id = ?1", [&task.id])
        .unwrap();
    let deleted = update(fetch(&state, &sink, &second.id, true).await);
    assert_eq!(deleted.changes["chores"]["order"], serde_json::json!([]));
    // A client with a missing base asks for a legacy full response. The next
    // opted-in reply must establish a new base rather than extend the lost one.
    assert!(matches!(
        fetch(&state, &sink, &second.id, false).await,
        FrontendEvent::WorkTree { .. }
    ));
    assert!(
        update(fetch(&state, &sink, &second.id, true).await)
            .base_sequence
            .is_none()
    );
    let reconnected = make_session_sink();
    assert!(
        update(fetch(&state, &reconnected, &second.id, true).await)
            .base_sequence
            .is_none()
    );
}

async fn fetch_selective(
    state: &TestServer,
    sink: &Arc<SessionSink>,
    product: &str,
    delta: bool,
    done_sections: Option<boss_protocol::DoneSectionSelection>,
) -> FrontendEvent {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(10_000);
    let id = format!("sel-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let ctx = state.dispatch_ctx(sink, "board-selective", &id);
    route(
        ctx,
        FrontendRequest::GetWorkTree {
            product_id: product.into(),
            fetch_seq: None,
            delta,
            done_sections,
        },
    )
    .await;
    let reply = sink.next().await.unwrap();
    assert_eq!(reply.request_id.as_deref(), Some(id.as_str()));
    reply.payload
}

fn mark_done_at(db: &boss_work_db::WorkDb, task_id: &str, completed_at: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'done', completed_at = ?2, updated_at = ?2 WHERE id = ?1",
            rusqlite::params![task_id, completed_at],
        )
        .unwrap();
}

fn mark_merging(db: &boss_work_db::WorkDb, task_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', merge_queue_state = 'queued' WHERE id = ?1",
            rusqlite::params![task_id],
        )
        .unwrap();
}

#[tokio::test]
async fn selective_done_sections_collapse_expand_deltas_deps_and_rollover() {
    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product_named(db, "selective-board");
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(product.id.clone())
                .name("Alpha")
                .goal("ship")
                .no_design_task(true)
                .build(),
        )
        .unwrap();

    // Reference time: Wednesday 2026-04-08T12:00:00Z (UTC, Sunday week-start).
    let now_utc = boss_engine_utils::iso8601::parse_stored_timestamp("2026-04-08T12:00:00Z").unwrap();

    let open_task = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Open task")
                .description("open")
                .build(),
        )
        .unwrap();
    let merging_task = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Merging task")
                .description("merging")
                .build(),
        )
        .unwrap();
    mark_merging(db, &merging_task.id);
    // Park the merging task to verify parked sidebar counts survive collapse.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET parked_at = '2026-04-08T10:00:00Z', parked_by = 'human' WHERE id = ?1",
            rusqlite::params![&merging_task.id],
        )
        .unwrap();

    let today_chore = boss_engine_runtime::test_support::create_test_chore(db, &product.id, "Today chore");
    mark_done_at(db, &today_chore.id, "2026-04-08T09:00:00Z");

    let yesterday_task = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name("Yesterday task")
                .description("yesterday")
                .build(),
        )
        .unwrap();
    mark_done_at(db, &yesterday_task.id, "2026-04-07T23:30:00Z");

    let last_week_chore = boss_engine_runtime::test_support::create_test_chore(db, &product.id, "Last week chore");
    mark_done_at(db, &last_week_chore.id, "2026-04-01T12:00:00Z");

    let earlier_prereq = boss_engine_runtime::test_support::create_test_chore(db, &product.id, "Earlier prereq");
    mark_done_at(db, &earlier_prereq.id, "2026-02-01T12:00:00Z");

    let earlier_isolated_a = boss_engine_runtime::test_support::create_test_chore(db, &product.id, "Earlier iso A");
    let earlier_isolated_b = boss_engine_runtime::test_support::create_test_chore(db, &product.id, "Earlier iso B");
    mark_done_at(db, &earlier_isolated_a.id, "2026-01-15T12:00:00Z");
    mark_done_at(db, &earlier_isolated_b.id, "2026-01-10T12:00:00Z");

    // Visible open_task depends on hidden earlier_prereq; isolated earlier pair has no path to visible cards.
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: open_task.id.clone(),
        prerequisite: earlier_prereq.id.clone(),
        relation: Some("blocks".into()),
    })
    .unwrap();
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: earlier_isolated_a.id.clone(),
        prerequisite: earlier_isolated_b.id.clone(),
        relation: Some("blocks".into()),
    })
    .unwrap();

    // 1. Omitted done_sections preserves full tree and omits new wire fields.
    let legacy_sink = make_session_sink();
    let legacy_event = fetch_selective(&state, &legacy_sink, &product.id, false, None).await;
    let legacy_json = serde_json::to_value(&legacy_event).unwrap();
    assert!(legacy_json.get("done_sections").is_none());
    assert!(legacy_json.get("dependency_refs").is_none());
    let FrontendEvent::WorkTree { tasks, chores, .. } = legacy_event else {
        panic!("expected WorkTree");
    };
    assert_eq!(tasks.len() + chores.len(), 8);

    // 2. Selective load with ONLY "today" expanded (merging, yesterday, last-week, earlier collapsed).
    let sel_today_only =
        boss_protocol::DoneSectionSelection::for_local_day(now_utc, 0, 1, [boss_protocol::DONE_BUCKET_TODAY.into()]);
    let sel_sink = make_session_sink();
    let first = update(fetch_selective(&state, &sel_sink, &product.id, true, Some(sel_today_only.clone())).await);
    assert!(first.base_sequence.is_none());
    let loaded_task_ids: std::collections::BTreeSet<_> = first.changes["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .chain(first.changes["chores"].as_array().unwrap().iter())
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        loaded_task_ids,
        std::collections::BTreeSet::from([open_task.id.clone(), today_chore.id.clone()])
    );

    // Verify scoped counts across every collapsible Done bucket.
    let sections: Vec<boss_protocol::DoneSectionSummary> =
        serde_json::from_value(first.changes["done_sections"].clone()).unwrap();
    let by_id: std::collections::HashMap<_, _> = sections.iter().map(|s| (s.id.as_str(), s)).collect();
    assert!(!by_id["merging"].expanded);
    assert_eq!(by_id["merging"].total_count, 1);
    assert_eq!(by_id["merging"].project_counts.get(&project.id), Some(&1));
    assert_eq!(by_id["merging"].parked_project_counts.get(&project.id), Some(&1));
    assert!(by_id["today"].expanded);
    assert_eq!(by_id["today"].total_count, 1);
    assert_eq!(by_id["today"].chore_count, 1);
    assert!(!by_id["yesterday"].expanded);
    assert_eq!(by_id["yesterday"].total_count, 1);
    assert_eq!(by_id["yesterday"].project_counts.get(&project.id), Some(&1));
    assert_eq!(by_id["last-week"].total_count, 1);
    assert_eq!(by_id["last-week"].chore_count, 1);
    assert_eq!(by_id["earlier"].total_count, 3);
    assert_eq!(by_id["earlier"].chore_count, 3);

    // Verify compact dependency_refs includes hidden prerequisite of visible open_task,
    // and excludes isolated collapsed-Done items.
    let dep_refs: Vec<boss_protocol::WorkItemReference> =
        serde_json::from_value(first.changes["dependency_refs"].clone()).unwrap();
    assert_eq!(dep_refs.len(), 1);
    assert_eq!(dep_refs[0].id, earlier_prereq.id);
    assert_eq!(dep_refs[0].name, "Earlier prereq");
    assert_eq!(dep_refs[0].status, boss_protocol::TaskStatus::Done);

    // Existing ID & short-ID retrieval RPCs remain usable for hidden collapsed items.
    for selector in [
        earlier_prereq.id.clone(),
        boss_protocol::short_id_wire_form(earlier_prereq.short_id.unwrap()),
    ] {
        let lookup_sink = make_session_sink();
        let ctx = state.dispatch_ctx(&lookup_sink, "lookup", "lookup-1");
        route(ctx, FrontendRequest::GetWorkItem { id: selector }).await;
        let FrontendEvent::WorkItemResult {
            item: boss_protocol::WorkItem::Chore(fetched),
        } = lookup_sink.next().await.unwrap().payload
        else {
            panic!("expected WorkItemResult::Chore");
        };
        assert_eq!(fetched.id, earlier_prereq.id);
    }

    // 3. Hidden-row update & bucket move while collapsed produce NO task/chore/runtime upserts.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET name = 'Earlier iso A renamed' WHERE id = ?1",
            rusqlite::params![&earlier_isolated_a.id],
        )
        .unwrap();
    let hidden_edit = update(fetch_selective(&state, &sel_sink, &product.id, true, Some(sel_today_only.clone())).await);
    assert_eq!(hidden_edit.base_sequence, Some(first.sequence));
    assert_eq!(hidden_edit.changes, serde_json::json!({}));

    // Move last_week_chore into earlier (both collapsed): ONLY done_sections counts change!
    mark_done_at(db, &last_week_chore.id, "2026-01-20T12:00:00Z");
    let bucket_move = update(fetch_selective(&state, &sel_sink, &product.id, true, Some(sel_today_only.clone())).await);
    assert!(bucket_move.changes.get("tasks").is_none());
    assert!(bucket_move.changes.get("chores").is_none());
    assert!(bucket_move.changes.get("task_runtimes").is_none());
    assert!(bucket_move.changes["done_sections"].get("order").is_none());
    let moved_upserts: Vec<boss_protocol::DoneSectionSummary> =
        serde_json::from_value(bucket_move.changes["done_sections"]["upserts"].clone()).unwrap();
    let moved_map: std::collections::HashMap<_, _> = moved_upserts.iter().map(|s| (s.id.as_str(), s)).collect();
    assert_eq!(moved_map["last-week"].total_count, 0);
    assert_eq!(moved_map["earlier"].total_count, 4);

    // 4. Expand "earlier" and "merging": all hidden rows become reachable and dep_refs clears.
    let sel_expanded = boss_protocol::DoneSectionSelection::for_local_day(
        now_utc,
        0,
        1,
        [
            boss_protocol::DONE_BUCKET_MERGING.into(),
            boss_protocol::DONE_BUCKET_TODAY.into(),
            boss_protocol::DONE_BUCKET_EARLIER.into(),
        ],
    );
    let expanded = update(fetch_selective(&state, &sel_sink, &product.id, true, Some(sel_expanded)).await);
    assert_eq!(expanded.changes["tasks"]["upserts"].as_array().unwrap().len(), 1);
    assert_eq!(expanded.changes["tasks"]["upserts"][0]["id"], merging_task.id);
    assert_eq!(expanded.changes["chores"]["upserts"].as_array().unwrap().len(), 4);
    assert_eq!(
        expanded.changes["dependency_refs"],
        serde_json::json!({"upserts": [], "order": []})
    );

    // Collapse back to today-only: rows tombstone cleanly via `order` with empty `upserts`.
    let collapsed = update(fetch_selective(&state, &sel_sink, &product.id, true, Some(sel_today_only)).await);
    assert_eq!(collapsed.changes["tasks"]["upserts"], serde_json::json!([]));
    assert_eq!(collapsed.changes["tasks"]["order"], serde_json::json!([open_task.id]));
    assert_eq!(collapsed.changes["chores"]["upserts"], serde_json::json!([]));
    assert_eq!(
        collapsed.changes["chores"]["order"],
        serde_json::json!([today_chore.id])
    );

    // 5. Timezone difference & day/week rollover:
    // yesterday_task was completed at 2026-04-07T23:30:00Z.
    // At 2026-04-08T01:30:00Z in UTC-5 (Tuesday 20:30 local), it is "today" (expanded)!
    let tz_now = boss_engine_utils::iso8601::parse_stored_timestamp("2026-04-08T01:30:00Z").unwrap();
    let sel_minus5 = boss_protocol::DoneSectionSelection::for_local_day(
        tz_now,
        -5 * 3600,
        1,
        [boss_protocol::DONE_BUCKET_TODAY.into()],
    );
    let FrontendEvent::WorkTree {
        tasks: tz_tasks,
        done_sections: tz_sections,
        ..
    } = fetch_selective(&state, &make_session_sink(), &product.id, false, Some(sel_minus5)).await
    else {
        panic!("expected WorkTree");
    };
    assert!(tz_tasks.iter().any(|t| t.id == yesterday_task.id));
    assert_eq!(tz_sections.iter().find(|s| s.id == "today").unwrap().total_count, 2);

    // Roll forward 14 days in UTC: every completed task moves into "earlier".
    let sel_rolled = boss_protocol::DoneSectionSelection::for_local_day(
        now_utc + 14 * 86_400,
        0,
        1,
        [boss_protocol::DONE_BUCKET_TODAY.into()],
    );
    let FrontendEvent::WorkTree {
        tasks: rolled_tasks,
        chores: rolled_chores,
        done_sections: rolled_sections,
        ..
    } = fetch_selective(&state, &make_session_sink(), &product.id, false, Some(sel_rolled)).await
    else {
        panic!("expected WorkTree");
    };
    assert_eq!(rolled_tasks.len(), 1); // only open_task
    assert!(rolled_chores.is_empty());
    assert_eq!(rolled_sections.iter().find(|s| s.id == "today").unwrap().total_count, 0);
    assert_eq!(
        rolled_sections.iter().find(|s| s.id == "earlier").unwrap().total_count,
        6
    );

    // 6. Cache separation: legacy full-tree fetch on the same ServerState still returns all 8 rows.
    let FrontendEvent::WorkTree {
        tasks: full_tasks,
        chores: full_chores,
        done_sections: full_sections,
        ..
    } = fetch_selective(&state, &make_session_sink(), &product.id, false, None).await
    else {
        panic!("expected WorkTree");
    };
    assert_eq!(full_tasks.len() + full_chores.len(), 8);
    assert!(full_sections.is_empty());
}
