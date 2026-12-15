use super::*;
use crate::run_done_backstop::DEFAULT_DECLARATION_HORIZON_SECS as HORIZON;

use boss_protocol::{ExecutionStatus, StopReason, WorkerEvent};

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/7000";

pub(super) fn stop() -> WorkerEvent {
    WorkerEvent::Stop {
        session_id: "session".into(),
        stop_reason: StopReason::Completed,
        stop_hook_active: false,
    }
}

fn post_tool() -> WorkerEvent {
    WorkerEvent::PostToolUse {
        session_id: "session".into(),
        tool_name: "Bash".into(),
        tool_input: serde_json::json!({}),
        tool_response: serde_json::json!({}),
    }
}

fn armed_harness(
    db: Arc<WorkDb>,
    execution_id: &str,
) -> (TestHarness, Arc<crate::live_worker_state::LiveWorkerStateRegistry>) {
    let mut harness = TestHarness::new(db, StubPrDetector::ok(None));
    let states = Arc::new(crate::live_worker_state::LiveWorkerStateRegistry::new());
    states.register_spawn(1, execution_id, "claude", 42, None);
    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags.set("worker_proposals", true).unwrap();
    flags.set("run_done_proposals_seam", true).unwrap();
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_command_observation(execution_id, PR_URL, true);
    harness.handler = harness
        .handler
        .with_staged_pr_urls(staged)
        .with_live_worker_states(states.clone())
        .with_feature_flags(flags)
        .with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
            execution_id,
            &BranchNaming::BossExecPrefix,
            None,
        )));
    (harness, states)
}

pub(super) fn expire_silence(
    handler: &WorkerCompletionHandler,
    states: &crate::live_worker_state::LiveWorkerStateRegistry,
    execution_id: &str,
) {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    // Past every kind's declaration window (the revision one is longest),
    // well inside the stuck-run bound: these tests exercise the ordinary
    // Stop-boundary ladder.
    states.set_declaration_activity_at_for_test(
        1,
        boss_engine_utils::iso8601::format_epoch_iso8601(
            now - crate::run_done_backstop::REVISION_DECLARATION_HORIZON_SECS - 1,
        ),
    );
    handler.run_done_silence_tracker.forget(execution_id);
    handler
        .run_done_silence_tracker
        .record(execution_id, now - HORIZON - 1, HORIZON);
}

pub(super) fn recorded_pr_harness(
    db: Arc<WorkDb>,
    execution_id: &str,
) -> (TestHarness, Arc<crate::live_worker_state::LiveWorkerStateRegistry>) {
    let (mut harness, states) = armed_harness(db, execution_id);
    harness
        .handler
        .feature_flags
        .set("pr_created_proposals_seam", true)
        .unwrap();
    // Simulate restart: no staged URL or retained nudge intent survives.
    harness.handler = harness
        .handler
        .with_staged_pr_urls(Arc::new(crate::pr_url_capture::StagedPrUrlCache::new()));
    states.register_spawn(1, execution_id, "agy", 42, None);
    (harness, states)
}

pub(super) fn record_pr(db: &WorkDb, execution_id: &str, chore_id: &str) {
    let payload = serde_json::json!({"pr_url": PR_URL}).to_string();
    let result = db
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id,
            work_item_id: chore_id,
            kind: ProposalKind::PrCreated,
            payload_json: &payload,
            idempotency_key: "record-pr",
        })
        .unwrap()
        .unwrap();
    assert_eq!(result.proposal.state, ProposalState::Applied);
}

#[tokio::test]
async fn bound_pr_idle_without_done_is_rechecked_nudged_and_closed_to_review() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    record_pr(&db, &execution_id, &chore_id);
    let (mut harness, states) = recorded_pr_harness(db.clone(), &execution_id);
    // Exercise the direct review transition without an automated review hold.
    harness.handler = harness.handler.with_max_review_cycles(0);
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    harness.handler = harness.handler.with_metrics(metrics.clone());
    states.apply_event(1, &stop());
    assert!(
        db.list_executions_pending_pr_detection()
            .unwrap()
            .contains(&execution_id)
    );
    assert!(harness.handler.pending_background_nudge_execution_ids().is_empty());
    // The durable sweep finds the bound PR after a restart, even without
    // another Stop callback. PR creation itself does not complete the run.
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert!(harness.probes.snapshot().is_empty());
    assert!(
        harness
            .handler
            .pending_background_nudge_execution_ids()
            .contains(&execution_id)
    );
    expire_silence(&harness.handler, &states, &execution_id);
    for count in 1..=3 {
        assert!(matches!(
            harness.handler.recheck_background_nudge(&execution_id).await,
            Some(StopOutcome::AwaitingRunDoneDeclaration { .. })
        ));
        assert_eq!(harness.probes.snapshot().len(), count);
        assert!(harness.probes.snapshot()[count - 1].1.contains("boss propose done"));
        assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    }
    let closed = harness.handler.recheck_background_nudge(&execution_id).await;
    assert!(matches!(closed, Some(StopOutcome::PrDetected { .. })), "{closed:?}");
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert!(execution.finished_at.is_some());
    assert!(db.execution_run_undeclared(&execution_id).unwrap());
    assert_eq!(db.execution_run_done_outcome(&execution_id).unwrap(), None);
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(task) => {
            assert_eq!(task.status, TaskStatus::InReview);
            assert_eq!(task.pr_url.as_deref(), Some(PR_URL));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert_eq!(harness.pane.calls.lock().await.len(), 1);
    assert_eq!(harness.cube.release_calls.lock().await.len(), 1);
    assert!(
        !db.list_executions_pending_pr_detection()
            .unwrap()
            .contains(&execution_id)
    );
    assert!(harness.handler.pending_background_nudge_execution_ids().is_empty());
    assert!(
        db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == RUN_UNDECLARED_ATTENTION_KIND && item.title.contains("review"))
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.undeclared_backstop.unanswered_declaration.attempted"),
        Some(1)
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.undeclared_backstop.unanswered_declaration.completed"),
        Some(1)
    );
}

#[tokio::test]
async fn recorded_pr_closure_preserves_automated_review_policy() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    record_pr(&db, &execution_id, &chore_id);
    let (harness, states) = recorded_pr_harness(db.clone(), &execution_id);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    for _ in 0..3 {
        harness.handler.recheck_for_pr(&execution_id).await;
    }
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::ReviewerEnqueued { .. }
    ));
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(harness.pane.calls.lock().await.len(), 1);
    assert_eq!(harness.cube.release_calls.lock().await.len(), 1);
    assert!(harness.handler.pending_background_nudge_execution_ids().is_empty());
}

#[tokio::test]
async fn recorded_pr_worker_can_keep_working_or_declare_a_wait_after_publication() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    record_pr(&db, &execution_id, &chore_id);
    let (harness, states) = recorded_pr_harness(db.clone(), &execution_id);
    states.apply_event(1, &post_tool());
    // Before the idle-tool bound, an open turn still holds the question.
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    states
        .set_declaration_activity_at_for_test(1, boss_engine_utils::iso8601::format_epoch_iso8601(now - HORIZON + 60));
    for _ in 0..5 {
        harness.handler.recheck_for_pr(&execution_id).await;
    }
    assert!(harness.probes.snapshot().is_empty());
    states.apply_event(1, &stop());
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    harness
        .handler
        .wait_registry
        .declare(&execution_id, "CI running".into(), None, 1800, now)
        .unwrap();
    for _ in 0..5 {
        assert!(matches!(
            harness.handler.recheck_for_pr(&execution_id).await,
            StopOutcome::WorkerWaitPending { .. }
        ));
    }
    assert!(harness.probes.snapshot().is_empty());
    assert!(harness.pane.calls.lock().await.is_empty());
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
}

#[tokio::test]
async fn armed_pr_with_continuous_tools_never_asks_or_spends_strikes() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db.clone(), &execution_id);
    // Each pass starts with a silence clock already past the horizon;
    // PostToolUse ingress alone must hold the question without any Stop.
    for _ in 0..8 {
        expire_silence(&harness.handler, &states, &execution_id);
        states.apply_event(1, &post_tool());
        assert!(matches!(
            harness.handler.recheck_for_pr(&execution_id).await,
            StopOutcome::AwaitingRunDoneDeclaration { .. }
        ));
        assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), None);
    }
    states.apply_event(1, &stop());
    assert!(matches!(
        harness.handler.on_stop(&execution_id).await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert!(harness.probes.snapshot().is_empty());
    assert!(harness.probes.deliver_snapshot().is_empty());
    assert!(harness.pane.calls.lock().await.is_empty());
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Running
    );
}

#[tokio::test]
async fn silence_during_an_open_turn_waits_for_stop_then_asks() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db, &execution_id);
    states.apply_event(
        1,
        &WorkerEvent::PreToolUse {
            session_id: "session".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    expire_silence(&harness.handler, &states, &execution_id);
    for _ in 0..5 {
        harness.handler.recheck_for_pr(&execution_id).await;
    }
    assert!(harness.probes.snapshot().is_empty());
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), None);
    // Only the silence after the tool returns counts. The turn can remain
    // open, and its eventual Stop is the first safe delivery opportunity.
    states.apply_event(1, &post_tool());
    // Before the idle-tool bound, an open turn still holds the question.
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    states
        .set_declaration_activity_at_for_test(1, boss_engine_utils::iso8601::format_epoch_iso8601(now - HORIZON + 60));
    harness.handler.recheck_for_pr(&execution_id).await;
    assert!(harness.probes.snapshot().is_empty());
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    assert!(matches!(
        harness.handler.on_stop(&execution_id).await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(harness.probes.snapshot().len(), 1);
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((1, 1)));
    assert!(harness.probes.snapshot()[0].1.contains("boss propose wait"));
}

#[tokio::test]
async fn declared_wait_answers_the_question_and_clears_strikes() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db, &execution_id);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    harness.handler.on_stop(&execution_id).await;
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((1, 1)));
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    harness
        .handler
        .wait_registry
        .declare(&execution_id, "validation running".into(), None, 1800, now)
        .unwrap();
    for _ in 0..5 {
        assert!(matches!(
            harness.handler.recheck_for_pr(&execution_id).await,
            StopOutcome::WorkerWaitPending { .. }
        ));
        assert!(matches!(
            harness.handler.on_stop(&execution_id).await,
            StopOutcome::WorkerWaitPending { .. }
        ));
        assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((0, 1)));
        assert!(matches!(
            harness.handler.recheck_background_nudge(&execution_id).await,
            Some(StopOutcome::WorkerWaitPending { .. })
        ));
    }
    assert_eq!(harness.probes.snapshot().len(), 1);
    assert!(harness.pane.calls.lock().await.is_empty());
    // Once the bounded answer expires, genuinely silent work is still asked.
    harness
        .handler
        .wait_registry
        .declare(&execution_id, "expired wait".into(), None, 1, now - 2)
        .unwrap();
    expire_silence(&harness.handler, &states, &execution_id);
    harness.handler.recheck_for_pr(&execution_id).await;
    assert_eq!(harness.probes.snapshot().len(), 2);
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((1, 2)));
}

#[tokio::test]
async fn unanswered_asks_park_with_attention_without_failure_or_teardown() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db.clone(), &execution_id);
    let before = db.get_execution(&execution_id).unwrap();
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    for _ in 0..3 {
        assert!(matches!(
            harness.handler.on_stop(&execution_id).await,
            StopOutcome::AwaitingRunDoneDeclaration { .. }
        ));
    }
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::RunUndeclaredParked { .. }
    ));
    let after = db.get_execution(&execution_id).unwrap();
    assert_eq!(after.status, ExecutionStatus::WaitingHuman);
    assert!(after.finished_at.is_none());
    assert!(db.execution_run_undeclared(&execution_id).unwrap());
    assert_eq!(after.workspace_path, before.workspace_path);
    assert_eq!(after.cube_lease_id, before.cube_lease_id);
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, TaskStatus::Active),
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(harness.pane.calls.lock().await.is_empty());
    assert!(harness.cube.release_calls.lock().await.is_empty());
    assert_eq!(harness.probes.snapshot().len(), 3);
    let attention = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        attention
            .iter()
            .filter(|item| item.kind == RUN_UNDECLARED_ATTENTION_KIND && item.status != "resolved")
            .count(),
        1
    );
    harness.handler.recheck_for_pr(&execution_id).await;
    assert_eq!(harness.probes.snapshot().len(), 3);
}

#[tokio::test]
async fn failed_declaration_delivery_is_retried_then_unanswered_asks_park() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db.clone(), &execution_id);
    harness.probes.hold_pending_turn_boundary(true);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    assert!(matches!(
        harness.handler.on_stop(&execution_id).await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(harness.probes.snapshot().len(), 1);
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((1, 1)));
    assert!(harness.probes.deliver_snapshot().is_empty());

    expire_silence(&harness.handler, &states, &execution_id);
    let retried = harness.handler.recheck_for_pr(&execution_id).await;
    assert!(
        matches!(retried, StopOutcome::AwaitingRunDoneDeclaration { ref reason } if reason.contains("awaiting delivery")),
        "a pending ask must be retried without a new strike: {retried:?}"
    );
    assert_eq!(harness.probes.snapshot().len(), 1);
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((1, 1)));
    assert_eq!(harness.probes.deliver_snapshot(), vec![execution_id.clone()]);

    harness.probes.mark_turn_boundary_probe_delivered();
    harness.probes.hold_pending_turn_boundary(false);
    expire_silence(&harness.handler, &states, &execution_id);
    for _ in 0..2 {
        assert!(matches!(
            harness.handler.on_stop(&execution_id).await,
            StopOutcome::AwaitingRunDoneDeclaration { .. }
        ));
    }
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::RunUndeclaredParked { .. }
    ));
    assert_eq!(harness.probes.snapshot().len(), 3);
    assert!(db.execution_run_undeclared(&execution_id).unwrap());
}

#[tokio::test]
async fn parked_run_that_later_declares_done_clears_the_stamp_and_attention() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db.clone(), &execution_id);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    for _ in 0..3 {
        harness.handler.on_stop(&execution_id).await;
    }
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::RunUndeclaredParked { .. }
    ));
    assert!(db.execution_run_undeclared(&execution_id).unwrap());
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((3, 3)));

    crate::test_support::declare_delivered(&db, &execution_id);
    assert!(!db.execution_run_undeclared(&execution_id).unwrap());
    let open = db
        .list_attention_items(&execution_id)
        .unwrap()
        .into_iter()
        .filter(|item| item.kind == RUN_UNDECLARED_ATTENTION_KIND && item.status != "resolved")
        .count();
    assert_eq!(open, 0);
}

#[tokio::test]
async fn resolving_undeclared_attention_asks_again_instead_of_reparking() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db.clone(), &execution_id);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    for _ in 0..3 {
        harness.handler.on_stop(&execution_id).await;
    }
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::RunUndeclaredParked { .. }
    ));
    assert_eq!(harness.probes.snapshot().len(), 3);
    db.resolve_attention_kind_for_execution(&execution_id, RUN_UNDECLARED_ATTENTION_KIND)
        .unwrap();
    expire_silence(&harness.handler, &states, &execution_id);
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert_eq!(harness.probes.snapshot().len(), 4);
    assert!(!db.execution_run_undeclared(&execution_id).unwrap());
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((1, 4)));
}

#[tokio::test]
async fn resumed_activity_drops_an_undelivered_declaration_ask_and_its_strike() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let (harness, states) = armed_harness(db, &execution_id);
    harness.probes.hold_pending_turn_boundary(true);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    harness.handler.on_stop(&execution_id).await;
    assert_eq!(harness.probes.snapshot().len(), 1);
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((1, 1)));
    states.apply_event(
        1,
        &WorkerEvent::PreToolUse {
            session_id: "session".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    expire_silence(&harness.handler, &states, &execution_id);
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::AwaitingRunDoneDeclaration { .. }
    ));
    assert!(
        harness.probes.clear_snapshot().contains(&execution_id),
        "the undelivered completion question must be dropped once activity resumes"
    );
    assert_eq!(harness.handler.nudge_breaker.counts(&execution_id), Some((0, 0)));
}
