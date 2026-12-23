use super::run_done_backstop::{expire_silence, record_pr, recorded_pr_harness, stop};
use super::*;
use crate::work::{FakePrStateChecker, PrOpenState};
use boss_protocol::WorkerEvent;
use boss_work_db_fixtures::WorkDbFixtures;

const PR: &str = "https://github.com/spinyfin/mono/pull/7000";

#[tokio::test]
async fn activity_wait_and_hold_during_head_lookup_abort_close_without_review_or_teardown() {
    for change in ["activity", "wait", "hold", "descendant"] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, chore, execution_id) = fixture(workspace.path());
        record_pr(&db, &execution_id, &chore);
        let (mut harness, states) = recorded_pr_harness(db.clone(), &execution_id);
        states.apply_event(1, &stop());
        expire_silence(&harness.handler, &states, &execution_id);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let verifier = StubBranchVerifier::builder()
            .result(Ok(expected_branch_name(
                &execution_id,
                &BranchNaming::BossExecPrefix,
                None,
            )))
            .fresh_head_gate((entered.clone(), release.clone()))
            .build();
        let descendants = Arc::new(SwitchDescendants(std::sync::atomic::AtomicBool::new(false)));
        harness.handler = harness.handler.with_background_activity_probe(descendants.clone());
        let execution = db.get_execution(&execution_id).unwrap();
        // Retain a recurring check before testing the close at its breaker cap.
        harness.handler.recheck_for_pr(&execution_id).await;
        harness.handler = harness.handler.with_branch_verifier(Arc::new(verifier));
        let (closed, ()) = tokio::join!(
            harness.handler.close_recorded_pr_after_unanswered_asks(&execution, 3),
            async {
                entered.notified().await;
                match change {
                    "descendant" => descendants.0.store(true, std::sync::atomic::Ordering::Release),
                    "activity" => {
                        states.apply_event(
                            1,
                            &WorkerEvent::PreToolUse {
                                session_id: "session".into(),
                                tool_name: "Bash".into(),
                                tool_input: serde_json::json!({}),
                            },
                        );
                    }
                    "wait" => {
                        harness
                            .handler
                            .wait_registry
                            .declare(
                                &execution_id,
                                "CI running".into(),
                                None,
                                1800,
                                boss_engine_utils::epoch_time::now_epoch_secs(),
                            )
                            .unwrap();
                    }
                    "hold" => {
                        harness
                            .handler
                            .hold_registry
                            .hold(&execution_id, Some("inspection".into()), 0);
                    }
                    _ => unreachable!(),
                }
                release.notify_one();
            }
        );
        assert!(
            matches!(closed, Some(StopOutcome::AwaitingRunDoneDeclaration { .. })),
            "{change}: {closed:?}"
        );
        assert!(db.get_execution(&execution_id).unwrap().status.is_live());
        assert!(!db.execution_run_undeclared(&execution_id).unwrap());
        assert!(
            db.list_executions(Some(&chore))
                .unwrap()
                .iter()
                .all(|run| run.kind != ExecutionKind::PrReview)
        );
        assert!(harness.pane.calls.lock().await.is_empty());
        assert!(harness.cube.release_calls.lock().await.is_empty());
        assert!(
            harness
                .handler
                .pending_background_nudge_execution_ids()
                .contains(&execution_id)
        );
        if change == "wait" {
            assert!(
                harness
                    .handler
                    .wait_registry
                    .active(&execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
                    .is_some()
            );
        }
    }
}

#[tokio::test]
async fn ended_turn_with_working_activity_defers_close() {
    // A zero horizon covers the reap that follows an expired mid-turn defer.
    for horizon in [None, Some(0)] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, chore, execution_id) = fixture(workspace.path());
        record_pr(&db, &execution_id, &chore);
        let (mut harness, states) = recorded_pr_harness(db.clone(), &execution_id);
        if let Some(horizon) = horizon {
            harness.handler = harness.handler.with_staged_pr_mid_turn_defer_secs(horizon);
        }
        states.apply_event(1, &stop());
        // A background subagent's tool hook lands after the main turn ended.
        states.apply_hook_event(
            1,
            crate::live_worker_state::HookOrigin {
                from_subagent: true,
                ..Default::default()
            },
            &WorkerEvent::PostToolUse {
                session_id: "session".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({}),
                tool_response: serde_json::json!({}),
            },
        );
        let activity = states.declaration_activity_for_run(&execution_id).unwrap();
        assert!(activity.at_turn_boundary && !activity.tool_in_flight);
        assert_eq!(
            states.activity_for_run(&execution_id),
            Some(boss_protocol::WorkerActivity::Working)
        );

        let execution = db.get_execution(&execution_id).unwrap();
        let outcome = harness
            .handler
            .close_recorded_pr_after_unanswered_asks(&execution, 3)
            .await;
        assert!(
            matches!(outcome, Some(StopOutcome::AwaitingRunDoneDeclaration { .. })),
            "{horizon:?}: {outcome:?}"
        );
        assert!(db.get_execution(&execution_id).unwrap().status.is_live());
        assert!(!db.execution_run_undeclared(&execution_id).unwrap());
        assert!(harness.pane.calls.lock().await.is_empty());
        assert!(harness.cube.release_calls.lock().await.is_empty());
    }
}

#[tokio::test]
async fn failed_terminal_write_parks_visibly_without_restarting_asks() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore, execution_id) = fixture(workspace.path());
    record_pr(&db, &execution_id, &chore);
    let (mut harness, states) = recorded_pr_harness(db.clone(), &execution_id);
    harness.handler = harness.handler.with_max_review_cycles(0);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_completion BEFORE UPDATE OF status ON work_executions
        WHEN NEW.status = 'completed' BEGIN SELECT RAISE(ABORT, 'terminal write refused'); END;",
        )
        .unwrap();
    for _ in 0..3 {
        harness.handler.recheck_for_pr(&execution_id).await;
    }
    assert!(matches!(
        harness.handler.recheck_for_pr(&execution_id).await,
        StopOutcome::RunUndeclaredParked { .. }
    ));
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::WaitingHuman
    );
    assert!(db.execution_run_undeclared(&execution_id).unwrap());
    assert!(
        db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == RUN_UNDECLARED_ATTENTION_KIND)
    );
    for _ in 0..3 {
        assert!(matches!(
            harness.handler.recheck_for_pr(&execution_id).await,
            StopOutcome::RunUndeclaredParked { .. }
        ));
    }
    assert_eq!(harness.probes.snapshot().len(), 3);
    assert!(harness.handler.pending_background_nudge_execution_ids().is_empty());
    assert!(harness.pane.calls.lock().await.is_empty());
    assert!(harness.cube.release_calls.lock().await.is_empty());
}

#[tokio::test]
async fn inherited_revision_pr_parks_and_does_not_retain_recurring_intent() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore, execution_id) = fixture(workspace.path());
    record_pr(&db, &execution_id, &chore);
    // Use the same inherited binding but no proposal from the revision run.
    db.mark_execution_redundant(&execution_id).unwrap();
    let revision = db
        .fixture_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&chore)
                .description("Review fixes")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let ready = db
        .list_executions(Some(&revision.id))
        .unwrap()
        .into_iter()
        .find(|run| run.status == ExecutionStatus::Ready)
        .unwrap();
    let (execution, _) = db
        .start_execution_run(
            &ready.id,
            "worker",
            "mono",
            "lease",
            "ws",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();
    let (harness, states) = recorded_pr_harness(db.clone(), &execution.id);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution.id);
    let horizon = crate::run_done_backstop::declaration_horizon_secs(&execution.kind);
    harness.handler.run_done_silence_tracker.forget(&execution.id);
    harness.handler.run_done_silence_tracker.record(
        &execution.id,
        boss_engine_utils::epoch_time::now_epoch_secs() - horizon - 1,
        horizon,
    );
    assert!(
        harness
            .handler
            .close_recorded_pr_after_unanswered_asks(&execution, 3)
            .await
            .is_none()
    );
    for _ in 0..3 {
        harness.handler.await_run_done_declaration(&execution, PR, true).await;
    }
    assert!(matches!(
        harness.handler.await_run_done_declaration(&execution, PR, true).await,
        StopOutcome::RunUndeclaredParked { .. }
    ));
    for _ in 0..3 {
        harness.handler.await_run_done_declaration(&execution, PR, true).await;
    }
    assert_eq!(harness.probes.snapshot().len(), 3);
    assert!(harness.handler.pending_background_nudge_execution_ids().is_empty());
    assert!(harness.pane.calls.lock().await.is_empty());
    assert!(harness.cube.release_calls.lock().await.is_empty());
}

#[tokio::test]
async fn project_task_producer_closes_to_review() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product, _, _) = fixture(workspace.path());
    let project = db
        .fixture_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&product)
                .name("Project")
                .build(),
        )
        .unwrap();
    let task = db
        .fixture_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(&product)
                .project_id(&project.id)
                .name("Implement feature")
                .build(),
        )
        .unwrap();
    let ready = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let (execution, _) = db
        .start_execution_run(
            &ready.id,
            "worker",
            "mono",
            "lease",
            "ws",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();
    record_pr(&db, &execution.id, &task.id);
    let (mut harness, states) = recorded_pr_harness(db.clone(), &execution.id);
    harness.handler = harness.handler.with_max_review_cycles(0);
    states.apply_event(1, &stop());
    let result = harness
        .handler
        .close_recorded_pr_after_unanswered_asks(&execution, 3)
        .await;
    assert!(matches!(result, Some(StopOutcome::PrDetected { .. })), "{result:?}");
    assert_eq!(
        db.get_execution(&execution.id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert!(matches!(db.get_work_item(&task.id).unwrap(), WorkItem::Task(task) if task.status == TaskStatus::InReview));
    assert_eq!(harness.pane.calls.lock().await.len(), 1);
    assert_eq!(harness.cube.release_calls.lock().await.len(), 1);
}

#[tokio::test]
async fn binding_guard_refusal_does_not_stamp_a_successful_undeclared_close() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product, chore, execution_id) = fixture(workspace.path());
    record_pr(&db, &execution_id, &chore);
    let other = create_test_chore(&db, product, "Other work");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = ?1 WHERE id = ?2", [PR, &other.id])
        .unwrap();
    let (harness, states) = recorded_pr_harness(db.clone(), &execution_id);
    states.apply_event(1, &stop());
    let execution = db.get_execution(&execution_id).unwrap();
    let outcome = harness
        .handler
        .close_recorded_pr_after_unanswered_asks(&execution, 3)
        .await;
    assert!(
        matches!(outcome, Some(StopOutcome::ForeignPrRefused { .. })),
        "{outcome:?}"
    );
    assert!(!db.execution_run_undeclared(&execution_id).unwrap());
    assert!(!db.get_execution(&execution_id).unwrap().status.is_live());
    assert!(!db.list_attention_items(&execution_id).unwrap().is_empty());
    assert!(
        db.list_executions(Some(&chore))
            .unwrap()
            .iter()
            .all(|run| run.kind != ExecutionKind::PrReview)
    );
}

#[tokio::test]
async fn silence_gate_preserves_an_awaiting_delivery_intent() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore, execution_id) = fixture(workspace.path());
    record_pr(&db, &execution_id, &chore);
    let (harness, states) = recorded_pr_harness(db.clone(), &execution_id);
    states.apply_event(1, &stop());
    expire_silence(&harness.handler, &states, &execution_id);
    let execution = db.get_execution(&execution_id).unwrap();
    harness.handler.await_run_done_declaration(&execution, PR, true).await;
    assert!(matches!(
        harness
            .handler
            .background_children_tracker
            .intent(&execution_id)
            .unwrap()
            .hold,
        NudgeHold::AwaitingDelivery
    ));
    harness.handler.run_done_silence_tracker.forget(&execution_id);
    states.set_declaration_activity_at_for_test(
        1,
        boss_engine_utils::iso8601::format_epoch_iso8601(boss_engine_utils::epoch_time::now_epoch_secs()),
    );
    harness.handler.await_run_done_declaration(&execution, PR, true).await;
    assert!(matches!(
        harness
            .handler
            .background_children_tracker
            .intent(&execution_id)
            .unwrap()
            .hold,
        NudgeHold::AwaitingDelivery
    ));
}

struct SwitchDescendants(std::sync::atomic::AtomicBool);
impl crate::background_children::BackgroundActivityProbe for SwitchDescendants {
    fn live_delegated_descendant_count(&self, _: &str) -> Result<usize, String> {
        Ok(usize::from(self.0.load(std::sync::atomic::Ordering::Acquire)))
    }
}
