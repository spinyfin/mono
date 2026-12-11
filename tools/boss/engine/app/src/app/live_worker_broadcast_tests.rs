use super::*;
use crate::app::tests::{make_session_sink, test_server_state_with_fakes};
use boss_engine_runtime::events_socket::IncomingHookEvent;
use boss_engine_runtime::test_support::{
    create_test_chore_manual, create_test_product, create_test_product_with_repo, seed_review_guide_series,
};
use boss_protocol::{
    CreateExecutionInput, DoingSection, ExecutionKind, ExecutionStatus, FrontendEvent, LiveWorkerState, QueuedDispatch,
    RequestExecutionInput, WorkerEvent,
};
use boss_work_db::db_diagnostics::read_volume::measure;
use std::collections::BTreeMap;
use std::sync::Arc;

const WORKERS: u8 = 32;
const ROUNDS: usize = 8;
// Each warm snapshot checks SQLite's data version once so commits from other
// connections are visible. Classification inputs stay in memory between writes.
const MAX_STATEMENTS_PER_SNAPSHOT: u64 = 1;
const MAX_STATEMENTS_PER_HOOK: f64 = 2.0;
const MAX_BUILDS_PER_SECOND: usize = 4;

fn workers(state: &ServerState) -> Vec<String> {
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "broadcast budget", Some("git@example.com:board.git"));
    (1..=WORKERS)
        .map(|slot| {
            let chore = create_test_chore_manual(db, product.id.clone(), format!("worker {slot}"));
            let execution = db
                .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
                .unwrap();
            db.start_execution_run(
                &execution.id,
                "worker",
                "repo",
                "lease",
                "workspace",
                "/tmp/board-budget",
            )
            .unwrap();
            state.live_worker_states.register_spawn_with_capabilities(
                slot,
                &execution.id,
                "claude-opus-4-7",
                4242,
                Some(boss_protocol::WorkItemBinding {
                    work_item_id: chore.id,
                    work_item_name: chore.name,
                    execution_id: execution.id.clone(),
                }),
                true,
                boss_engine_live_worker_state::LiveSpawnRouting::new("main", execution.kind.as_str()),
            );
            state.worker_registry.register_run_slot(&execution.id, slot);
            execution.id
        })
        .collect()
}

async fn hook(state: &Arc<ServerState>, run: &str, round: usize) -> u64 {
    let event = IncomingHookEvent::for_test(
        WorkerEvent::PreToolUse {
            session_id: "budget-session".into(),
            tool_name: format!("tool-{round}"),
            tool_input: serde_json::Value::Null,
        },
        Some(run.into()),
        None,
    );
    // measure is thread-local: wrap each poll, never an await, to avoid
    // charging unrelated tasks or missing reads after a yield.
    let mut dispatch = std::pin::pin!(crate::app::dispatch_live_worker_state(state, &event));
    let mut statements = 0;
    std::future::poll_fn(|cx| {
        let (result, reads) = measure(|| dispatch.as_mut().poll(cx));
        statements += reads.statements;
        result
    })
    .await;
    statements
}

#[tokio::test(start_paused = true)]
async fn hook_burst_cost_budget() {
    let (state, _dir) = test_server_state_with_fakes();
    let runs = workers(&state);
    let sink = make_session_sink();
    state.topic_broker.register_session("budget", sink.clone()).await;
    state
        .topic_broker
        .subscribe("budget", &[TOPIC_WORKER_LIVE_STATES.into()])
        .await;
    // Keep virtual time under explicit control while real blocking jobs run.
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    state.broadcast_live_worker_states().await;
    sink.next().await.unwrap();
    state
        .background
        .live_worker_broadcast
        .observations
        .lock()
        .unwrap()
        .clear();
    let mut hook_statements = 0;
    let mut baseline_statements = 0;
    for round in 0..ROUNDS {
        for run in &runs {
            hook_statements += hook(&state, run, round).await;
            // Measure a cold projection to show the uncached input cost.
            let (_, reads) = measure(|| {
                let uncached = crate::app::live_worker_board_projection::LiveWorkerBoardProjection::default();
                state.live_worker_board_snapshot_with(&uncached)
            });
            baseline_statements += reads.statements;
        }
        assert_eq!(
            state
                .background
                .live_worker_broadcast
                .observations
                .lock()
                .unwrap()
                .len(),
            round,
            "cooldown must hold across idle bursts"
        );
        tokio::time::advance(LIVE_WORKER_BROADCAST_INTERVAL).await;
        let envelope = sink.next().await.unwrap();
        let FrontendEvent::WorkerLiveStatesDelta { update } = envelope.payload else {
            panic!("board delta")
        };
        let states = update.upserts;
        assert_eq!(states.len(), usize::from(WORKERS));
        assert!(
            states
                .iter()
                .all(|s| s.current_tool.as_deref() == Some(&format!("tool-{round}")))
        );
    }
    clock_guard.abort();
    let observations = state.background.live_worker_broadcast.observations.lock().unwrap();
    let hooks = usize::from(WORKERS) * ROUNDS;
    let statements: u64 = observations.iter().map(|(_, count)| count).sum();
    eprintln!(
        "board cost: hooks={hooks}, before builds/hook=1, before statements/hook={}, after builds/hook={}, after statements/hook={}, hook-only statements/hook={}, snapshot statements={:?}",
        (baseline_statements + hook_statements) as f64 / hooks as f64,
        observations.len() as f64 / hooks as f64,
        (statements + hook_statements) as f64 / hooks as f64,
        hook_statements as f64 / hooks as f64,
        observations.iter().map(|(_, count)| count).collect::<Vec<_>>()
    );
    assert_eq!(observations.len(), ROUNDS);
    for pair in observations.windows(2) {
        assert!(pair[1].0 - pair[0].0 >= LIVE_WORKER_BROADCAST_INTERVAL);
    }
    for (start, _) in observations.iter() {
        assert!(
            observations
                .iter()
                .filter(|(at, _)| *at >= *start && *at < *start + Duration::from_secs(1))
                .count()
                <= MAX_BUILDS_PER_SECOND
        );
    }
    assert!(
        observations
            .iter()
            .all(|(_, count)| *count == MAX_STATEMENTS_PER_SNAPSHOT)
    );
    assert!(hook_statements as f64 / hooks as f64 <= MAX_STATEMENTS_PER_HOOK);
    assert_eq!(statements, ROUNDS as u64 * MAX_STATEMENTS_PER_SNAPSHOT);
}

#[tokio::test(start_paused = true)]
async fn slow_build_is_single_flight_and_keeps_the_final_hook() {
    let (state, _dir) = test_server_state_with_fakes();
    let sink = make_session_sink();
    state.topic_broker.register_session("trailing", sink.clone()).await;
    state
        .topic_broker
        .subscribe("trailing", &[TOPIC_WORKER_LIVE_STATES.into()])
        .await;
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (resume, blocked) = std::sync::mpsc::channel();
    *state.background.live_worker_broadcast.completion_gate.lock().unwrap() = Some((entered, blocked));
    state.broadcast_live_worker_states().await;
    ready.await.unwrap();
    let runs = workers(&state);
    for run in &runs {
        hook(&state, run, 99).await;
    }
    // Hooks complete while the first snapshot is still in flight, even
    // after several rate-limit intervals. No second builder may start.
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        state
            .background
            .live_worker_broadcast
            .observations
            .lock()
            .unwrap()
            .len(),
        1
    );
    resume.send(()).unwrap();
    loop {
        let envelope = sink.next().await.unwrap();
        let (states, doing_sections) = match envelope.payload {
            FrontendEvent::WorkerLiveStatesList {
                states, doing_sections, ..
            } => (states, doing_sections),
            FrontendEvent::WorkerLiveStatesDelta { update } => (update.upserts, update.doing_sections.unwrap()),
            other => panic!("board frame: {other:?}"),
        };
        if !states.is_empty() {
            assert_eq!(states.len(), usize::from(WORKERS));
            assert_eq!(doing_sections.len(), usize::from(WORKERS));
            assert!(states.iter().all(|s| s.current_tool.as_deref() == Some("tool-99")));
            break;
        }
    }
    assert_eq!(
        state
            .background
            .live_worker_broadcast
            .observations
            .lock()
            .unwrap()
            .len(),
        2
    );
    clock_guard.abort();
}

fn snapshot_parts(
    state: &ServerState,
) -> (
    Vec<LiveWorkerState>,
    BTreeMap<String, DoingSection>,
    BTreeMap<String, QueuedDispatch>,
) {
    let FrontendEvent::WorkerLiveStatesList {
        states,
        doing_sections,
        queued_dispatch,
        ..
    } = state.live_worker_board_snapshot()
    else {
        panic!("board frame")
    };
    (states, doing_sections, queued_dispatch)
}

fn snapshot_doing(state: &ServerState) -> BTreeMap<String, DoingSection> {
    snapshot_parts(state).1
}

/// An adopted slot has no registry binding, so the classifier reads its
/// execution row. A write to that row must be visible on the next snapshot.
#[test]
fn execution_identity_write_is_reflected_in_the_next_snapshot() {
    let (state, _dir) = test_server_state_with_fakes();
    let product = create_test_product_with_repo(&state.work_db, "identity", Some("git@example.com:id.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "adopted");
    let execution = state
        .work_db
        .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
        .unwrap();
    state
        .live_worker_states
        .register_spawn(1, &execution.id, "model", 0, None);

    assert_eq!(snapshot_doing(&state)[&chore.id], DoingSection::Coding);

    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'pr_review' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();

    assert_eq!(snapshot_doing(&state)[&chore.id], DoingSection::Reviewing);
}

/// A separately opened writable connection must invalidate the projection.
#[test]
fn independent_execution_write_is_reflected_in_the_next_snapshot() {
    let (state, _dir) = test_server_state_with_fakes();
    let product = create_test_product_with_repo(&state.work_db, "identity", Some("git@example.com:id.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "adopted");
    let execution = state
        .work_db
        .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
        .unwrap();
    state
        .live_worker_states
        .register_spawn(1, &execution.id, "model", 0, None);

    assert_eq!(snapshot_doing(&state)[&chore.id], DoingSection::Coding);

    state
        .work_db
        .connect_new()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'pr_review' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();

    assert_eq!(snapshot_doing(&state)[&chore.id], DoingSection::Reviewing);
}

/// A review-guide binding resolves through its comparison's series root.
/// Moving the series must move the card on the next snapshot.
#[test]
fn owner_write_is_reflected_in_the_next_snapshot() {
    let (state, _dir) = test_server_state_with_fakes();
    let product = create_test_product_with_repo(&state.work_db, "owner", Some("git@example.com:owner.git"));
    let first = create_test_chore_manual(&state.work_db, product.id.clone(), "first");
    let second = create_test_chore_manual(&state.work_db, product.id.clone(), "second");
    let (_, comparison) = seed_review_guide_series(&state.work_db, &first.id);
    state.live_worker_states.register_spawn_with_capabilities(
        1,
        "run-guide",
        "model",
        0,
        Some(boss_protocol::WorkItemBinding {
            work_item_id: comparison.clone(),
            work_item_name: "guide".into(),
            execution_id: "run-guide".into(),
        }),
        true,
        boss_engine_live_worker_state::LiveSpawnRouting::new("review", ExecutionKind::PrReviewGuide.as_str()),
    );

    assert_eq!(snapshot_doing(&state)[&first.id], DoingSection::Reviewing);

    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_source_series SET root_task_id = ?1
             WHERE id = (SELECT series_id FROM pr_review_guide_source_comparisons WHERE id = ?2)",
            rusqlite::params![second.id, comparison],
        )
        .unwrap();

    let sections = snapshot_doing(&state);
    assert_eq!(sections[&second.id], DoingSection::Reviewing);
    assert!(!sections.contains_key(&first.id));
}

/// The held-revision projection is a recursive query over tasks, executions
/// and review batches. Each of its write paths must invalidate it.
#[test]
fn ai_review_writes_are_reflected_in_the_next_snapshot() {
    let (state, _dir) = test_server_state_with_fakes();
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "ai review", Some("git@example.com:ai.git"));
    let root = create_test_chore_manual(db, product.id.clone(), "root");
    let revision = create_test_chore_manual(db, product.id.clone(), "revision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?1, status = 'active',
                    pr_url = 'https://github.com/example/repo/pull/1' WHERE id = ?2",
            rusqlite::params![root.id, revision.id],
        )
        .unwrap();
    let implementation = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = '1', created_at = '1' WHERE id = ?1",
            [&implementation.id],
        )
        .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    assert_eq!(snapshot_doing(&state)[&revision.id], DoingSection::Reviewing);

    // Execution write: the review finished, so the held revision is released.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&review.id],
        )
        .unwrap();
    assert!(!snapshot_doing(&state).contains_key(&revision.id));

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&review.id],
        )
        .unwrap();
    assert_eq!(snapshot_doing(&state)[&revision.id], DoingSection::Reviewing);

    // Task write: the revision left the state the chain walk considers.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision.id])
        .unwrap();
    assert!(!snapshot_doing(&state).contains_key(&revision.id));
}

/// Batch rows are the other write path into held-review stages: a cycle
/// entering consolidation and a member reporting must both be visible.
#[test]
fn ai_review_batch_write_is_reflected_in_the_next_snapshot() {
    let (state, _dir) = test_server_state_with_fakes();
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "ai batch", Some("git@example.com:batch.git"));
    let root = create_test_chore_manual(db, product.id.clone(), "root");
    let revision = create_test_chore_manual(db, product.id.clone(), "revision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?1, status = 'active',
                    pr_url = 'https://github.com/example/repo/pull/2' WHERE id = ?2",
            rusqlite::params![root.id, revision.id],
        )
        .unwrap();
    let implementation = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET started_at = '1', created_at = '1' WHERE id = ?1",
            [&implementation.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batches
                (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                 pr_number, pr_url, status, target_sha, updated_at)
             VALUES ('batch1', ?1, 'base', '{}', '2', 'pre_merge', 2,
                     'https://github.com/example/repo/pull/2', 'collecting', 'head', '2')",
            [&root.id],
        )
        .unwrap();
    assert!(!snapshot_doing(&state).contains_key(&revision.id));

    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'supervising' WHERE id = 'batch1'",
            [],
        )
        .unwrap();
    assert_eq!(snapshot_doing(&state)[&revision.id], DoingSection::Reviewing);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batches SET status = 'collecting' WHERE id = 'batch1'",
            [],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_batch_members
                (id, batch_id, attempt, created_at, provider_effort, requested_driver,
                 resolved_model, role, status, updated_at)
             VALUES ('member1', 'batch1', 1, '2', 'medium', 'claude', 'model',
                     'claude_reviewer', 'reported', '2')",
            [],
        )
        .unwrap();
    assert_eq!(snapshot_doing(&state)[&revision.id], DoingSection::Reviewing);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_batch_members SET status = 'pending' WHERE id = 'member1'",
            [],
        )
        .unwrap();
    assert!(!snapshot_doing(&state).contains_key(&revision.id));

    // A started failed batch needs readmission until a verdict settles it.
    db.connect()
        .unwrap()
        .execute_batch(
            "UPDATE pr_review_batch_members SET status = 'reported' WHERE id = 'member1';
         UPDATE pr_review_batches SET status = 'failed' WHERE id = 'batch1';",
        )
        .unwrap();
    assert_eq!(snapshot_doing(&state)[&revision.id], DoingSection::Reviewing);
    db.connect().unwrap().execute(
        "INSERT INTO pr_review_verdicts(id, execution_id, work_item_id, head_sha, gate_outcome, created_at, batch_id)
         VALUES ('settled', ?1, ?2, 'head', 'clean', '3', 'batch1')",
        rusqlite::params![implementation.id, root.id]).unwrap();
    assert!(!snapshot_doing(&state).contains_key(&revision.id));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_verdicts SET gate_outcome = 'stale_head' WHERE id = 'settled'",
            [],
        )
        .unwrap();
    assert_eq!(snapshot_doing(&state)[&revision.id], DoingSection::Reviewing);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head' WHERE id = ?1", [&root.id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_verdicts(id, execution_id, work_item_id, head_sha, gate_outcome, created_at)
         VALUES ('skip', ?1, ?2, 'head', 'skipped_noop', '4')",
            rusqlite::params![implementation.id, root.id],
        )
        .unwrap();
    assert!(!snapshot_doing(&state).contains_key(&revision.id));
    db.set_review_skip_settlement(false).unwrap();
    assert_eq!(snapshot_doing(&state)[&revision.id], DoingSection::Reviewing);
    db.set_review_skip_settlement(true).unwrap();
    assert!(!snapshot_doing(&state).contains_key(&revision.id));
}

#[test]
fn experiment_write_is_reflected_in_the_next_snapshot() {
    let (state, _dir) = test_server_state_with_fakes();
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "experiments", Some("git@example.com:exp.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), "experiment worker");
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
        .unwrap();
    state.live_worker_states.register_spawn_with_capabilities(
        1,
        &execution.id,
        "model",
        0,
        Some(boss_protocol::WorkItemBinding {
            work_item_id: chore.id.clone(),
            work_item_name: chore.name.clone(),
            execution_id: execution.id.clone(),
        }),
        true,
        boss_engine_live_worker_state::LiveSpawnRouting::new("main", execution.kind.as_str()),
    );

    let (states, _, _) = snapshot_parts(&state);
    assert!(states[0].experiments.arms.is_none());

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET experiment_arms = '{\"exp\":\"treatment\"}' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();

    let (states, _, _) = snapshot_parts(&state);
    assert_eq!(
        states[0]
            .experiments
            .arms
            .as_ref()
            .and_then(|arms| arms.get("exp"))
            .map(String::as_str),
        Some("treatment")
    );
}

/// The queue order is projected by the dispatcher's own invalidation path;
/// the snapshot must serve that projection, not a stale copy.
#[test]
fn queued_dispatch_write_is_reflected_in_the_next_snapshot() {
    let (state, _dir) = test_server_state_with_fakes();
    let db = &state.work_db;
    let product = create_test_product(db);
    let first = create_test_chore_manual(db, product.id.clone(), "first");
    let second = create_test_chore_manual(db, product.id.clone(), "second");
    let first_execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(first.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let second_execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(second.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET created_at = CASE id WHEN ?1 THEN '1000' ELSE '1001' END
             WHERE id IN (?1, ?2)",
            rusqlite::params![first_execution.id, second_execution.id],
        )
        .unwrap();
    assert!(state.refresh_queued_dispatch());
    let (_, _, order) = snapshot_parts(&state);
    assert_eq!(order[&first.id].position, Some(0));
    assert_eq!(order[&second.id].position, Some(1));

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_not_before = '99999999999' WHERE id = ?1",
            [&first_execution.id],
        )
        .unwrap();
    assert!(state.refresh_queued_dispatch());

    let (_, _, order) = snapshot_parts(&state);
    assert_eq!(order[&first.id].position, None);
    assert_eq!(order[&second.id].position, Some(0));
}

#[test]
fn comment_and_project_owner_writes_move_the_live_card() {
    let (state, _dir) = test_server_state_with_fakes();
    let db = &state.work_db;
    let product = create_test_product(db);
    let mut roots = Vec::new();
    for name in ["first", "second"] {
        let project = db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name(name)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let task: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT id FROM tasks WHERE project_id = ?1 AND kind = 'design'",
                [&project.id],
                |row| row.get(0),
            )
            .unwrap();
        roots.push((project.id, task));
    }
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_repo_remote_url = 'git@example.com:doc.git',
            design_doc_branch = 'main', design_doc_path = 'design.md' WHERE id = ?1",
            [&roots[0].0],
        )
        .unwrap();
    let (series, _) = seed_review_guide_series(db, &roots[0].1);
    db.connect().unwrap().execute(
        "INSERT INTO work_comments(id, artifact_kind, artifact_id, doc_version, anchor_json, body, author, status, created_at, updated_at)
         VALUES ('cmt_owner', 'pr_review_guide', ?1, 'v1', '{}', 'question', 'human', 'open', '1', '1')", [&series]).unwrap();
    state.live_worker_states.register_spawn_with_capabilities(
        1,
        "answer",
        "model",
        0,
        Some(boss_protocol::WorkItemBinding {
            work_item_id: "cmt_owner".into(),
            work_item_name: "answer".into(),
            execution_id: "answer".into(),
        }),
        true,
        boss_engine_live_worker_state::LiveSpawnRouting::new("main", ExecutionKind::AnswerAgent.as_str()),
    );
    assert!(snapshot_doing(&state).contains_key(&roots[0].1));
    db.connect().unwrap().execute(
        "UPDATE work_comments SET artifact_kind = 'pr_doc', artifact_id = 'pr_doc:git@example.com:doc.git:main:design.md' WHERE id = 'cmt_owner'", []).unwrap();
    assert!(snapshot_doing(&state).contains_key(&roots[0].1));
    // Change the comment's artifact so its owning card actually moves.
    let (second_series, _) = boss_engine_runtime::test_support::seed_review_guide_series_for_pr(
        db,
        &roots[1].1,
        "https://github.com/acme/widget/pull/10",
        "base",
        "head",
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_comments SET artifact_kind = 'pr_review_guide', artifact_id = ?1 WHERE id = 'cmt_owner'",
            [&second_series],
        )
        .unwrap();
    assert!(snapshot_doing(&state).contains_key(&roots[1].1));
    db.connect().unwrap().execute("UPDATE work_comments SET artifact_kind = 'pr_doc', artifact_id = 'pr_doc:git@example.com:doc.git:main:design.md' WHERE id = 'cmt_owner'", []).unwrap();
    assert!(snapshot_doing(&state).contains_key(&roots[0].1));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_path = NULL WHERE id = ?1",
            [&roots[0].0],
        )
        .unwrap();
    assert!(!snapshot_doing(&state).contains_key(&roots[0].1));
    db.connect().unwrap().execute("UPDATE projects SET design_doc_repo_remote_url = 'git@example.com:doc.git', design_doc_branch = 'main', design_doc_path = 'design.md' WHERE id = ?1", [&roots[1].0]).unwrap();
    assert!(snapshot_doing(&state).contains_key(&roots[1].1));
}

#[path = "worker_live_traffic_tests.rs"]
mod traffic;
