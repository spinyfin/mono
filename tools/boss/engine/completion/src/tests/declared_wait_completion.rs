//! A published PR must not turn a worker's declared wait into completion.
use super::*;

const PR: &str = "https://github.com/spinyfin/mono/pull/826";
const FLAG: &str = "completion_respects_declared_wait";

fn staged_harness(db: Arc<WorkDb>, execution_id: &str) -> TestHarness {
    let mut harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_if_unset(execution_id, PR);
    harness.handler = harness
        .handler
        .with_staged_pr_urls(staged)
        .with_wait_registry(Arc::new(crate::wait_registry::WaitRegistry::with_work_db(db)));
    harness
}

fn declare_wait(handler: &WorkerCompletionHandler, execution_id: &str, duration: u64, now: i64) {
    handler
        .wait_registry
        .declare(execution_id, "waiting for CI".into(), None, duration, now)
        .unwrap();
}

#[tokio::test]
async fn staged_revision_wait_survives_stop_and_periodic_recheck_until_expiry() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, revision, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    assert!(harness.handler.feature_flags.is_enabled(FLAG));
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    declare_wait(&harness.handler, &execution_id, 1800, now);

    for outcome in [
        harness.handler.on_stop(&execution_id).await,
        harness.handler.recheck_for_pr(&execution_id).await,
        harness.handler.on_stop(&execution_id).await,
    ] {
        assert!(matches!(outcome, StopOutcome::WorkerWaitPending { .. }), "{outcome:?}");
    }
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(execution.status.is_live());
    assert!(execution.finished_at.is_none());
    assert!(db.execution_stop_seen(&execution_id).unwrap());
    let WorkItem::Task(task) = db.get_work_item(&revision).unwrap() else {
        panic!("expected revision task")
    };
    assert_eq!(task.status, TaskStatus::Active);
    assert!(harness.pane.calls.lock().await.is_empty());
    assert!(harness.cube.release_calls.lock().await.is_empty());
    assert!(harness.probes.snapshot().is_empty());
    assert_eq!(harness.handler.staged_pr_urls.get(&execution_id).as_deref(), Some(PR));
    assert!(harness.handler.wait_registry.active(&execution_id, now).is_some());
    assert!(
        harness
            .handler
            .pending_background_nudge_execution_ids()
            .contains(&execution_id)
    );

    // A lapsed declaration must not turn this into a permanent completion hold.
    declare_wait(&harness.handler, &execution_id, 1, now - 2);
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(harness.cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

#[tokio::test]
async fn staged_revision_without_wait_still_finalizes_at_stop() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(harness.cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

#[tokio::test]
async fn disabling_wait_guard_restores_staged_stop_completion_immediately() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let mut harness = staged_harness(db.clone(), &execution_id);
    harness.handler.feature_flags = Arc::new(
        harness
            .handler
            .feature_flags
            .with_path(workspace.path().join("feature-flags.toml")),
    );
    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    assert!(matches!(
        harness.handler.on_stop(&execution_id).await,
        StopOutcome::WorkerWaitPending { .. }
    ));
    harness.handler.feature_flags.set(FLAG, false).unwrap();
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
}

#[tokio::test]
async fn explicit_done_can_complete_a_revision_during_its_wait() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    assert!(matches!(
        harness.handler.on_stop(&execution_id).await,
        StopOutcome::WorkerWaitPending { .. }
    ));
    declare_delivered(&db, &execution_id);
    let outcome = harness
        .handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(harness.cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

#[tokio::test]
async fn durable_wait_survives_registry_restart_and_expiry_is_observed() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let mut harness = staged_harness(db.clone(), &execution_id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    declare_wait(&harness.handler, &execution_id, 1800, now);
    harness.handler.wait_registry = Arc::new(crate::wait_registry::WaitRegistry::with_work_db(db.clone()));
    assert!(harness.handler.wait_registry.active(&execution_id, now).is_none());
    for outcome in [
        harness.handler.on_stop(&execution_id).await,
        harness.handler.recheck_for_pr(&execution_id).await,
    ] {
        assert!(matches!(outcome, StopOutcome::WorkerWaitPending { .. }), "{outcome:?}");
    }
    assert!(matches!(
        harness.handler.recheck_background_nudge(&execution_id).await,
        Some(StopOutcome::WorkerWaitPending { .. })
    ));
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    assert!(harness.cube.release_calls.lock().await.is_empty());
    // A new expired generation replaces the old active row; a fresh registry
    // must observe expiry rather than resurrecting the superseded generation.
    declare_wait(&harness.handler, &execution_id, 1, now - 2);
    harness.handler.wait_registry = Arc::new(crate::wait_registry::WaitRegistry::with_work_db(db.clone()));
    assert!(harness.handler.active_completion_wait(&execution_id).unwrap().is_none());
    assert!(
        db.list_execution_guardrail_events(&execution_id)
            .unwrap()
            .iter()
            .any(|event| event.event_kind == boss_work_db::ExecutionGuardrailEventKind::WaitExpired)
    );
}

#[tokio::test]
async fn wait_accepted_during_verification_prevents_stop_and_recheck_teardown() {
    for recheck in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
        let mut harness = staged_harness(db.clone(), &execution_id);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let verifier = StubBranchVerifier::builder()
            .result(Ok(expected_branch_name(
                &execution_id,
                &BranchNaming::BossExecPrefix,
                None,
            )))
            .head_oid_gate(std::sync::Mutex::new(Some((entered.clone(), release.clone()))))
            .build();
        harness.handler = harness.handler.with_branch_verifier(Arc::new(verifier));
        let (outcome, ()) = tokio::join!(
            async {
                if recheck {
                    harness.handler.recheck_for_pr(&execution_id).await
                } else {
                    harness.handler.on_stop(&execution_id).await
                }
            },
            async {
                tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
                    .await
                    .expect("PR head verification was not reached");
                declare_wait(
                    &harness.handler,
                    &execution_id,
                    1800,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                );
                release.notify_one();
            }
        );
        assert!(
            !matches!(outcome, StopOutcome::PrDetected { .. } | StopOutcome::PrMerged { .. }),
            "{outcome:?}"
        );
        assert!(db.get_execution(&execution_id).unwrap().status.is_live());
        assert!(harness.cube.release_calls.lock().await.is_empty());
        assert!(harness.pane.calls.lock().await.is_empty());
    }
}

#[tokio::test]
async fn wait_preserves_escalation_precedence_and_unpublished_revision_push_intent() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, revision, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    harness.handler.staged_pr_urls.forget(&execution_id);
    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::WorkerWaitPending { .. }), "{outcome:?}");
    assert!(
        harness
            .publisher
            .publish_calls
            .lock()
            .await
            .iter()
            .any(|event| event.3 == "worker_wait_pending")
    );
    let intent = harness
        .handler
        .background_children_tracker
        .intent(&execution_id)
        .unwrap();
    assert_eq!(intent.fingerprint, format!("push_existing:{PR}"));
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &revision,
        kind: ProposalKind::EffortEscalation,
        payload_json: r#"{"requested_level":"large","reason":"needs investigation"}"#,
        idempotency_key: "wait-escalation",
    })
    .unwrap()
    .unwrap();
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::EscalationPending { .. }), "{outcome:?}");
    assert!(harness.probes.clear_calls.lock().unwrap().contains(&execution_id));
    assert!(harness.probes.snapshot().is_empty());
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
}

#[tokio::test]
async fn expired_idle_wait_preserves_operator_hold_and_blocker_precedence() {
    use boss_engine_live_worker_state::LiveWorkerStateRegistry;
    use boss_protocol::{StopReason, WorkerEvent};

    for mode in ["operator_hold", "worker_blocker"] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, revision, execution_id) = revision_fixture(workspace.path(), PR, "oid_unknown");
        let mut harness = staged_harness(db.clone(), &execution_id);
        harness.handler.staged_pr_urls.forget(&execution_id);

        // Live worker state shows an eligible idle boundary with `held = false`
        // so the test specifically exercises hold_registry / blocker precedence.
        let live = Arc::new(LiveWorkerStateRegistry::new());
        live.register_spawn(1, &execution_id, "codex", 0, None);
        live.apply_event(
            1,
            &WorkerEvent::Stop {
                session_id: "s1".into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        assert!(live.wait_resume_token(&execution_id).is_some());
        harness.handler = harness.handler.with_live_worker_states(live);

        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        harness
            .handler
            .wait_registry
            .declare_with(
                crate::wait_registry::DeclareWaitInput::builder()
                    .execution_id(&execution_id)
                    .reason("waiting for CI")
                    .duration_secs(60)
                    .now_epoch_secs(now - 120)
                    .proposal_id(format!("prop-{mode}"))
                    .build(),
            )
            .unwrap();

        match mode {
            "operator_hold" => {
                harness
                    .handler
                    .hold_registry
                    .hold(&execution_id, Some("inspecting".into()), now);
            }
            "worker_blocker" => {
                db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                    execution_id: &execution_id,
                    work_item_id: &revision,
                    kind: ProposalKind::Blocked,
                    payload_json: r#"{"reason":"awaiting human decision"}"#,
                    idempotency_key: "expired-wait-blocker",
                })
                .unwrap()
                .unwrap();
            }
            _ => unreachable!(),
        }

        let outcome = harness.handler.on_stop(&execution_id).await;
        match mode {
            "operator_hold" => {
                assert!(matches!(outcome, StopOutcome::Held { .. }), "{mode}: got {outcome:?}");
                assert!(
                    harness
                        .publisher
                        .publish_calls
                        .lock()
                        .await
                        .iter()
                        .any(|event| event.3 == "worker_held"),
                    "operator hold must publish worker_held"
                );
            }
            "worker_blocker" => {
                assert!(
                    matches!(outcome, StopOutcome::EscalationPending { .. }),
                    "{mode}: got {outcome:?}"
                );
                assert!(
                    harness
                        .publisher
                        .publish_calls
                        .lock()
                        .await
                        .iter()
                        .any(|event| event.3 == "worker_escalation_pending"),
                    "worker blocker must publish worker_escalation_pending"
                );
            }
            _ => unreachable!(),
        }
        assert!(
            harness.probes.recheck_expired_wait_calls.lock().unwrap().is_empty(),
            "{mode}: suppressed expired wait must not schedule fallback rechecks"
        );
    }
}

#[tokio::test]
async fn restart_does_not_restore_cancelled_or_released_waits() {
    for release in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
        let mut harness = staged_harness(db.clone(), &execution_id);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let wait = harness
            .handler
            .wait_registry
            .declare(&execution_id, "CI running".into(), None, 1800, now)
            .unwrap();
        if release {
            assert!(
                harness
                    .handler
                    .wait_registry
                    .release(&execution_id, wait.holder_id, now, "CI finished")
            );
        } else {
            assert!(
                harness
                    .handler
                    .wait_registry
                    .cancel_active(&execution_id, now, "cancelled")
            );
        }
        harness.handler.wait_registry = Arc::new(crate::wait_registry::WaitRegistry::with_work_db(db.clone()));
        assert!(harness.handler.active_completion_wait(&execution_id).unwrap().is_none());
        let outcome = harness.handler.on_stop(&execution_id).await;
        assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    }
}

#[tokio::test]
async fn cancel_after_restart_settles_the_durable_wait() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let mut harness = staged_harness(db.clone(), &execution_id);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    declare_wait(&harness.handler, &execution_id, 1800, now);
    harness.handler.wait_registry = Arc::new(crate::wait_registry::WaitRegistry::with_work_db(db.clone()));
    assert!(harness.handler.active_completion_wait(&execution_id).unwrap().is_some());

    assert!(
        harness
            .handler
            .wait_registry
            .cancel_active(&execution_id, now, "project_plan_review_resolved")
    );
    assert!(harness.handler.active_completion_wait(&execution_id).unwrap().is_none());
    assert!(
        !harness
            .handler
            .wait_registry
            .cancel_active(&execution_id, now, "project_plan_review_resolved")
    );
}

#[tokio::test]
async fn stop_records_command_and_proposal_errors_during_wait() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    crate::proposal_channel_error::register_metrics(&harness.handler.metrics);
    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    harness.handler.staged_proposal_channel_errors.record_if_unset(
        &execution_id,
        "boss propose wait",
        "error: [validation_failed] invalid duration",
    );
    harness
        .handler
        .staged_unobserved_commands
        .record(&execution_id, "bazel test //tools/boss/...");
    harness.handler.on_stop(&execution_id).await;
    assert!(
        db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == crate::codex_unobserved_command::UNOBSERVED_COMMAND_ATTENTION_KIND)
    );
    assert!(
        db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == crate::proposal_channel_error::PROPOSAL_CHANNEL_ERROR_ATTENTION_KIND)
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
}

#[tokio::test]
async fn a_declared_wait_does_not_hide_a_pending_command() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    assert_eq!(
        harness
            .handler
            .stage_unobserved_command(&execution_id, "bazel test //tools/boss/..."),
        Some(crate::codex_unobserved_command::RecordOutcome::Staged)
    );
    harness.handler.on_stop(&execution_id).await;
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    assert!(
        db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == crate::codex_unobserved_command::UNOBSERVED_COMMAND_ATTENTION_KIND)
    );
    assert!(
        harness
            .handler
            .staged_unobserved_commands
            .consume_unresolved(&execution_id)
    );
}

#[tokio::test]
async fn an_unobserved_command_is_staged_unless_a_wait_excuses_it() {
    use crate::codex_unobserved_command::RecordOutcome;
    const COMMAND: &str = "bazel test //tools/boss/...";
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let mut harness = staged_harness(db.clone(), &execution_id);
    harness.handler.feature_flags = Arc::new(
        harness
            .handler
            .feature_flags
            .with_path(workspace.path().join("feature-flags.toml")),
    );
    let stage = |handler: &WorkerCompletionHandler, command: &str| {
        let outcome = handler.stage_unobserved_command(&execution_id, command);
        handler.staged_unobserved_commands.consume_unresolved(&execution_id);
        outcome
    };

    // No declared wait.
    assert_eq!(stage(&harness.handler, COMMAND), Some(RecordOutcome::Staged));

    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    // A wait never excuses a proposal submission or a refused tool call.
    let refused = format!("{}call=1", crate::driver::agy::REFUSED_TOOL_PREFIX);
    for command in ["\"$BOSS_BIN\" propose done --outcome delivered", refused.as_str()] {
        assert_eq!(
            stage(&harness.handler, command),
            Some(RecordOutcome::Staged),
            "{command}"
        );
    }

    // The new kill switch restores the legacy declared-wait exception.
    harness
        .handler
        .feature_flags
        .set(crate::feature_flags::NATIVE_COMMAND_WAITING_FLAG, false)
        .unwrap();

    // Kill switch off: a declared wait excuses nothing.
    let flag = crate::feature_flags::END_TURN_WHILE_WAITING_FLAG;
    harness.handler.feature_flags.set(flag, false).unwrap();
    assert_eq!(
        stage(&harness.handler, "bazel build //..."),
        Some(RecordOutcome::Staged)
    );
    harness.handler.feature_flags.set(flag, true).unwrap();
    assert_eq!(stage(&harness.handler, "bazel query //..."), None);

    // A run claiming there was nothing to do still has to observe its commands.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET run_done_outcome = 'no_changes_needed', run_done_declared_at = '1' WHERE id = ?1",
            rusqlite::params![execution_id],
        )
        .unwrap();
    assert_eq!(
        stage(&harness.handler, "bazel cquery //..."),
        Some(RecordOutcome::Staged)
    );
}
