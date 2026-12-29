//! Declaration-versus-recovery authority at the PR final transition.
//!
//! These exercise the production inference callers (Stop, poller recheck,
//! late/crash recovery) through `finalize_pr_transition`: an active or
//! liveness-unknown worker keeps its declaration requirement, a confirmed
//! dead worker may be recovered, and the flag-off rollback restores the
//! previous inference decisions.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::recovery::{RecoveryLivenessProbe, RecoveryWorkerLiveness};

const PR: &str = "https://github.com/spinyfin/mono/pull/4242";

/// Production flag defaults: `worker_terminal_protocol` and the
/// recovery-only switch are both on.
fn recovery_flags(path: &std::path::Path) -> Arc<crate::feature_flags::FeatureFlagsStore> {
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        path.join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags
}

fn active_states(execution_id: &str) -> Arc<crate::live_worker_state::LiveWorkerStateRegistry> {
    let states = Arc::new(crate::live_worker_state::LiveWorkerStateRegistry::new());
    states.register_spawn(1, execution_id, "claude", 42, None);
    states
}

/// The test adapter backed only by the in-memory registry. Production uses
/// the host's combined live-registry + durable-pid probe.
fn registry_liveness(
    states: &Arc<crate::live_worker_state::LiveWorkerStateRegistry>,
) -> Arc<dyn RecoveryLivenessProbe> {
    Arc::new(crate::recovery::LiveRegistryRecoveryLiveness::new(states.clone()))
}

#[tokio::test]
async fn active_worker_stop_pr_does_not_complete_without_declaration() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let states = active_states(&execution_id);
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_metrics(metrics.clone());

    let outcome = handler.on_stop(&execution_id).await;

    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "an active worker's hook-observed PR must not complete its undeclared run; got {outcome:?}",
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    assert!(
        db.list_executions(Some(&chore_id))
            .unwrap()
            .iter()
            .all(|execution| execution.kind != ExecutionKind::PrReview),
        "an undeclared active run must not be queued for review"
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(task) => {
            assert_eq!(task.status, TaskStatus::Active);
            assert!(task.pr_url.is_none(), "deferred completion must not bind the PR");
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert_eq!(
        metrics.counter_value("completion_recovery.cold_lookup.worker_active.attempted"),
        Some(1)
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.cold_lookup.worker_active.deferred"),
        Some(1)
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.cold_lookup.worker_active.completed"),
        None
    );
}

#[tokio::test]
async fn active_worker_merged_pr_does_not_take_the_done_shortcut() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let states = active_states(&execution_id);
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(
        db.clone(),
        StubPrDetector::ok_status(PrStatus::Merged { url: PR.into() }),
    );
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_metrics(metrics.clone());

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "a merged bound PR must not complete an active undeclared run; got {outcome:?}",
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(task) => assert_ne!(task.status, TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_active.deferred"),
        Some(1)
    );
}

#[tokio::test]
async fn liveness_unknown_fails_closed_for_poller_rechecks() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    // No live registry and no host probe: the conservative default is
    // Unknown, which must never be treated as proof of death.
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_metrics(metrics.clone());

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "unknown liveness must retain the declaration requirement; got {outcome:?}",
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_liveness_unknown.deferred"),
        Some(1)
    );
}

#[tokio::test]
async fn confirmed_dead_worker_is_recovered_and_counted() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    // The host adapter is installed but has no live slot for this run, so
    // it returns Dead. This is the restart/crash shape: no in-memory worker
    // and no surviving durable pid.
    let states = Arc::new(crate::live_worker_state::LiveWorkerStateRegistry::new());
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_metrics(metrics.clone())
        .with_max_review_cycles(0);

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert_eq!(outcome, StopOutcome::PrDetected { pr_url: PR.into() });
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(task) => {
            assert_eq!(task.status, TaskStatus::InReview);
            assert_eq!(task.pr_url.as_deref(), Some(PR));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_gone.attempted"),
        Some(1)
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_gone.completed"),
        Some(1)
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_gone.deferred"),
        None
    );
}

#[tokio::test]
async fn flag_off_restores_active_worker_inference() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let states = active_states(&execution_id);
    let flags = recovery_flags(workspace.path());
    flags.set("pr_inference_recovery_only", false).unwrap();
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)));
    let handler = handler
        .with_feature_flags(flags)
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_metrics(metrics.clone())
        .with_max_review_cycles(0);

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert_eq!(outcome, StopOutcome::PrDetected { pr_url: PR.into() });
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, TaskStatus::InReview),
        other => panic!("expected chore, got {other:?}"),
    }
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_active.deferred"),
        None,
        "the rollback path must not emit recovery-only counters",
    );
}

#[tokio::test]
async fn github_outage_leaves_the_run_for_a_later_pass() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let states = active_states(&execution_id);
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::err("gh: 502 Bad Gateway"));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_metrics(metrics.clone());

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert_eq!(outcome, StopOutcome::DetectorFailed);
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, TaskStatus::Active),
        other => panic!("expected chore, got {other:?}"),
    }
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_active.deferred"),
        None,
        "a GitHub outage is not a recovery decision and must not be counted as one",
    );
}

/// Liveness that starts dead and is flipped by an external-IO seam during
/// the same finalization.
struct SwitchLiveness(Arc<AtomicBool>);

impl RecoveryLivenessProbe for SwitchLiveness {
    fn recovery_liveness(&self, _execution_id: &str) -> RecoveryWorkerLiveness {
        if self.0.load(Ordering::Acquire) {
            RecoveryWorkerLiveness::Alive
        } else {
            RecoveryWorkerLiveness::Dead
        }
    }
}

/// Review admission is external IO after the early authority check. Flip
/// liveness inside it to prove the final transition rechecks rather than
/// trusting the earlier answer.
struct ActivatingEnqueuer {
    alive: Arc<AtomicBool>,
}

#[async_trait]
impl ReviewBatchEnqueuer for ActivatingEnqueuer {
    async fn enqueue_guarded(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
        admission: boss_observation_contracts::ReviewAdmission<'_>,
    ) -> anyhow::Result<Option<crate::work::ReviewBatchDispatch>> {
        self.alive.store(true, Ordering::Release);
        if admission.eligible.is_some_and(|check| !check()) {
            return Ok(None);
        }
        self.enqueue(db, work_item_id, repo_remote_url, pr_url, review_pool_size)
            .await
            .map(Some)
    }

    async fn enqueue(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
    ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
        let input = crate::review_batch_input_from_metadata(
            db,
            work_item_id,
            pr_url,
            serde_json::json!({
                "baseRefOid": "base-sha", "headRefOid": "head-sha",
                "files": [{"path": "src/lib.rs"}], "additions": 12, "deletions": 3
            }),
        )?;
        db.create_pre_merge_review_batch_for_pool(input, repo_remote_url, review_pool_size)
    }
}

#[tokio::test]
async fn final_transition_rechecks_liveness_after_external_io() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let alive = Arc::new(AtomicBool::new(false));
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_recovery_liveness(Arc::new(SwitchLiveness(alive.clone())))
        .with_metrics(metrics.clone())
        .with_review_batch_enqueuer(Arc::new(ActivatingEnqueuer { alive: alive.clone() }));

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert!(
        alive.load(Ordering::Acquire),
        "the external-IO seam must have run before the final gate",
    );
    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "a worker that appeared after the early check must still block completion; got {outcome:?}",
    );
    assert!(db.review_batches_for_cycle_root(&chore_id).unwrap().is_empty());
    assert!(db.get_revision_stop_contributed_head(&execution_id).unwrap().is_none());
    assert!(db.list_attention_items(&execution_id).unwrap().is_empty());
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_active.deferred"),
        Some(1)
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_gone.completed"),
        None,
        "the earlier dead-liveness answer must not authorize completion",
    );
}

#[tokio::test]
async fn dead_worker_with_an_operator_hold_is_not_recovered() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let states = Arc::new(crate::live_worker_state::LiveWorkerStateRegistry::new());
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_metrics(metrics.clone())
        .with_max_review_cycles(0);
    handler.hold_registry.hold(&execution_id, Some("inspection".into()), 0);

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "an operator hold must protect the row even when the worker is gone; got {outcome:?}",
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.operator_hold.deferred"),
        Some(1)
    );
}

#[tokio::test]
async fn explicit_declaration_authorizes_an_active_worker() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    report_pr_created(&db, &execution_id, PR);
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::RunDone,
        payload_json: r#"{"outcome":"delivered","summary":"opened the PR"}"#,
        idempotency_key: "done-recovery-test",
    })
    .unwrap()
    .unwrap();
    let states = active_states(&execution_id);
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)));
    let verifier = StubBranchVerifier::ok(&expected_branch_name(
        &execution_id,
        &BranchNaming::BossExecPrefix,
        None,
    ));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_branch_verifier(verifier)
        .with_metrics(metrics.clone())
        .with_max_review_cycles(0);

    let outcome = handler.recheck_for_pr(&execution_id).await;

    assert_eq!(outcome, StopOutcome::PrDetected { pr_url: PR.into() });
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_active.deferred"),
        None,
        "a declaration is explicit authority, not a recovery",
    );
}

#[tokio::test]
async fn non_delivered_declaration_does_not_finalize_a_captured_pr_as_delivery() {
    for at_stop in [true, false] {
        for blocked in [true, false] {
            let workspace = tempdir().unwrap();
            let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
            if blocked {
                declare_blocked(&db, &execution_id);
            } else {
                declare_no_changes_needed(&db, &execution_id);
            }
            let states = active_states(&execution_id);
            let detector = StubPrDetector::ok(None);
            let TestHarness { handler, pane, .. } = TestHarness::new(db.clone(), detector.clone());
            let verifier = StubBranchVerifier::ok(&expected_branch_name(
                &execution_id,
                &BranchNaming::BossExecPrefix,
                None,
            ));
            let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
            staged.record_command_observation(&execution_id, PR, true);
            let handler = handler
                .with_feature_flags(recovery_flags(workspace.path()))
                .with_live_worker_states(states.clone())
                .with_recovery_liveness(registry_liveness(&states))
                .with_branch_verifier(verifier)
                .with_staged_pr_urls(staged)
                .with_max_review_cycles(0);
            handler.verify_staged_pr_url_after_capture(&execution_id, false).await;

            let outcome = if at_stop {
                handler.on_stop(&execution_id).await
            } else {
                handler.recheck_for_pr(&execution_id).await
            };

            assert!(
                !matches!(
                    outcome,
                    StopOutcome::PrDetected { .. } | StopOutcome::ReviewerEnqueued { .. }
                ),
                "stop={at_stop} blocked={blocked}: a non-delivered declaration must not complete \
                 as a successful delivery; got {outcome:?}",
            );
            match db.get_work_item(&chore_id).unwrap() {
                WorkItem::Chore(task) => {
                    assert_ne!(
                        task.status,
                        TaskStatus::InReview,
                        "stop={at_stop} blocked={blocked}: inferred InReview would treat a \
                         non-delivery as delivered"
                    );
                }
                other => panic!("expected chore, got {other:?}"),
            }
            if blocked || !at_stop {
                assert!(
                    db.get_execution(&execution_id).unwrap().status.is_live(),
                    "stop={at_stop} blocked={blocked}: the run must stay live for its own \
                     declaration finalizer; got {outcome:?}",
                );
                assert!(
                    matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
                    "stop={at_stop} blocked={blocked}: expected the declaration backstop, got {outcome:?}",
                );
                assert!(pane.calls.lock().await.is_empty());
            }
            if blocked || !at_stop {
                let source = if at_stop { "hook" } else { "poller" };
                assert_eq!(
                    handler.metrics.counter_value(&format!(
                        "completion_recovery.{source}.non_delivery_declaration.deferred"
                    )),
                    Some(1),
                );
            }
            assert_eq!(detector.call_count(), 0, "captured evidence must bypass cold lookup");
        }
    }
}

#[tokio::test]
async fn captured_and_durable_urls_share_recovery_authority_at_stop_and_recheck() {
    for at_stop in [true, false] {
        for proposed in [true, false] {
            for liveness in [
                RecoveryWorkerLiveness::Alive,
                RecoveryWorkerLiveness::Dead,
                RecoveryWorkerLiveness::Unknown,
            ] {
                for enabled in [true, false] {
                    let workspace = tempdir().unwrap();
                    let (_dir, db, _, chore, execution_id) = fixture(workspace.path());
                    let flags = recovery_flags(workspace.path());
                    flags.set("pr_inference_recovery_only", enabled).unwrap();
                    let states = active_states(&execution_id);
                    let detector = StubPrDetector::ok(None);
                    let TestHarness { handler, pane, .. } = TestHarness::new(db.clone(), detector.clone());
                    let verifier = StubBranchVerifier::ok(&expected_branch_name(
                        &execution_id,
                        &BranchNaming::BossExecPrefix,
                        None,
                    ));
                    let mut handler = handler
                        .with_feature_flags(flags)
                        .with_live_worker_states(states)
                        .with_recovery_liveness(Arc::new(FixedLiveness(liveness)))
                        .with_branch_verifier(verifier)
                        .with_max_review_cycles(0);
                    if proposed {
                        db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                            execution_id: &execution_id,
                            work_item_id: &chore,
                            kind: ProposalKind::PrCreated,
                            payload_json: &serde_json::json!({"pr_url": PR}).to_string(),
                            idempotency_key: "recovery-pr",
                        })
                        .unwrap()
                        .unwrap();
                    } else {
                        let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
                        staged.record_command_observation(&execution_id, PR, true);
                        handler = handler.with_staged_pr_urls(staged);
                        handler.verify_staged_pr_url_after_capture(&execution_id, false).await;
                    }
                    let outcome = if at_stop {
                        handler.on_stop(&execution_id).await
                    } else {
                        handler.recheck_for_pr(&execution_id).await
                    };
                    // Rollback preserves the older declaration-only early gate,
                    // including for dead workers; the new policy admits recovery.
                    let recovered = enabled && liveness == RecoveryWorkerLiveness::Dead;
                    if recovered {
                        assert!(
                            matches!(outcome, StopOutcome::PrDetected { .. }),
                            "stop={at_stop} proposal={proposed}: {outcome:?}"
                        );
                        assert_eq!(
                            db.get_execution(&execution_id).unwrap().status,
                            ExecutionStatus::Completed
                        );
                        let source = if !at_stop {
                            "poller"
                        } else if proposed {
                            "proposal"
                        } else {
                            "hook"
                        };
                        assert_eq!(
                            handler
                                .metrics
                                .counter_value(&format!("completion_recovery.{source}.worker_gone.completed")),
                            Some(1)
                        );
                    } else {
                        assert!(
                            matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
                            "stop={at_stop} proposal={proposed} live={liveness:?} enabled={enabled}: {outcome:?}"
                        );
                        assert!(db.get_execution(&execution_id).unwrap().status.is_live());
                        assert!(pane.calls.lock().await.is_empty());
                        if enabled {
                            let source = if !at_stop {
                                "poller"
                            } else if proposed {
                                "proposal"
                            } else {
                                "hook"
                            };
                            let reason = if liveness == RecoveryWorkerLiveness::Alive {
                                "worker_active"
                            } else {
                                "worker_liveness_unknown"
                            };
                            assert_eq!(
                                handler
                                    .metrics
                                    .counter_value(&format!("completion_recovery.{source}.{reason}.deferred")),
                                Some(1)
                            );
                        }
                    }
                    assert_eq!(detector.call_count(), 0, "captured evidence must bypass cold lookup");
                }
            }
        }
    }
}

struct FixedLiveness(RecoveryWorkerLiveness);
impl RecoveryLivenessProbe for FixedLiveness {
    fn recovery_liveness(&self, _: &str) -> RecoveryWorkerLiveness {
        self.0
    }
}

#[tokio::test]
async fn expired_mid_turn_revision_that_defers_does_not_report_a_reap() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let states = active_states(&execution_id);
    states.apply_event(
        1,
        &boss_protocol::WorkerEvent::PreToolUse {
            session_id: "session".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::Value::Null,
        },
    );
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok("new-head".into())).await;
    verifier.set_fresh_head_oid(Ok("new-head".into())).await;
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_if_unset(&execution_id, PR);
    let TestHarness { handler, pane, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_staged_pr_urls(staged)
        .with_branch_verifier(verifier)
        .with_staged_pr_mid_turn_defer_secs(0);
    let outcome = handler.recheck_for_pr(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "{outcome:?}"
    );
    assert_eq!(handler.metrics.counter_value("completion.mid_turn_reap.total"), Some(0));
    assert!(
        !db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == MID_TURN_REAP_ATTENTION_KIND)
    );
    assert!(pane.calls.lock().await.is_empty());
}

struct RecoveryPrProbe {
    merged: bool,
    queued: bool,
    head: &'static str,
}
#[async_trait]
impl MergeProbe for RecoveryPrProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Ok(PrLifecycleProbe::builder()
            .url(url)
            .head_ref_oid(self.head)
            .state(if self.merged {
                PrLifecycleState::Merged
            } else {
                PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus::clean())
            })
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .in_merge_queue(self.queued)
            .maybe_merge_queue_entry_state(self.queued.then(|| "AWAITING_CHECKS".to_owned()))
            .build())
    }
}

#[tokio::test]
async fn bound_revision_stop_paths_require_authority_and_preserve_contribution() {
    for path in ["merged", "queued", "conflict", "ci"] {
        for enabled in [true, false] {
            let workspace = tempdir().unwrap();
            let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let (_dir, db, execution_id, parent_id, attempt_id) = match path {
                "conflict" => {
                    let (dir, db, _, parent, _, exec, attempt) = conflict_revision_fixture(workspace.path(), PR, head);
                    db.insert_trunk_merge_intent(
                        crate::work::TrunkMergeIntentInsertInput::builder()
                            .work_item_id(parent.as_str())
                            .pr_url(PR)
                            .pr_number(4242)
                            .repo("spinyfin/mono")
                            .target_branch("main")
                            .initial_trunk_state(crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
                            .build(),
                    )
                    .unwrap()
                    .expect("the parent has no other queue intent");
                    (dir, db, exec, Some(parent), Some(attempt))
                }
                "ci" => {
                    let (dir, db, _, parent, _, exec, attempt) = ci_revision_fixture(
                        workspace.path(),
                        PR,
                        head,
                        r#"[{"name":"build","conclusion":"FAILURE","target_url":"","provider":"other","provider_job_id":null}]"#,
                    );
                    (dir, db, exec, Some(parent), Some(attempt))
                }
                _ => {
                    let (dir, db, _, _, exec) = revision_fixture(workspace.path(), PR, head);
                    (dir, db, exec, None, None)
                }
            };
            let flags = recovery_flags(workspace.path());
            flags.set("pr_inference_recovery_only", enabled).unwrap();
            let states = active_states(&execution_id);
            let verifier = StubBranchVerifier::ok("boss/parent");
            verifier.set_head_oid(Ok(head.into())).await;
            verifier.set_fresh_head_oid(Ok(head.into())).await;
            let TestHarness {
                handler, pane, cube, ..
            } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
            let handler = handler
                .with_feature_flags(flags)
                .with_live_worker_states(states.clone())
                .with_recovery_liveness(registry_liveness(&states))
                .with_branch_verifier(super::conflict_delivery::published_verifier(verifier, Ok(head)))
                .with_merge_probe(Arc::new(RecoveryPrProbe {
                    merged: path == "merged",
                    queued: path == "queued",
                    head,
                }))
                .with_max_review_cycles(0);
            let outcome = handler.on_stop(&execution_id).await;
            if enabled {
                assert!(
                    matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
                    "{path}: {outcome:?}"
                );
                assert!(db.get_execution(&execution_id).unwrap().status.is_live());
                assert!(pane.calls.lock().await.is_empty());
                assert!(cube.release_calls.lock().await.is_empty());
                assert_eq!(
                    db.get_execution(&execution_id).unwrap().pr_head_before.as_deref(),
                    Some(head),
                    "{path}: deferral must retain the contribution baseline"
                );
                if path == "conflict" {
                    let attempt = attempt_id.as_deref().unwrap();
                    let parent = parent_id.as_deref().unwrap();
                    assert_ne!(
                        db.get_conflict_resolution(attempt).unwrap().unwrap().status,
                        "succeeded",
                        "deferred conflict Stop must leave the attempt non-terminal"
                    );
                    match db.get_work_item(parent).unwrap() {
                        WorkItem::Chore(task) | WorkItem::Task(task) => {
                            assert_eq!(task.status, TaskStatus::Blocked);
                            assert_eq!(task.blocked_reason.as_deref(), Some("merge_conflict"));
                        }
                        other => panic!("expected parent chore, got {other:?}"),
                    }
                    let intent = db.get_active_trunk_merge_intent(parent).unwrap().unwrap();
                    assert_eq!(
                        intent.last_trunk_state.as_deref(),
                        Some(crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
                        "deferred conflict Stop must not release queue intent"
                    );
                }
                if path == "ci" {
                    let attempt = attempt_id.as_deref().unwrap();
                    let parent = parent_id.as_deref().unwrap();
                    assert_ne!(
                        db.get_ci_remediation(attempt).unwrap().unwrap().status,
                        "succeeded",
                        "deferred CI Stop must leave the attempt non-terminal"
                    );
                    match db.get_work_item(parent).unwrap() {
                        WorkItem::Chore(task) | WorkItem::Task(task) => {
                            assert_eq!(task.status, TaskStatus::Blocked);
                            assert_eq!(task.blocked_reason.as_deref(), Some("ci_failure"));
                        }
                        other => panic!("expected parent chore, got {other:?}"),
                    }
                }
            } else {
                assert!(
                    matches!(
                        outcome,
                        StopOutcome::SignalAlreadyCleared { .. }
                            | StopOutcome::DeliverableSatisfied { .. }
                            | StopOutcome::PrMerged { .. }
                    ),
                    "rollback {path}: {outcome:?}"
                );
                assert!(!db.get_execution(&execution_id).unwrap().status.is_live());
            }
        }
    }
}

#[tokio::test]
async fn restarted_wait_and_worker_signal_block_direct_and_automatic_completion() {
    for signal in [false, true] {
        for automatic in [false, true] {
            let workspace = tempdir().unwrap();
            let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
            let registry = crate::wait_registry::WaitRegistry::with_work_db(db.clone());
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            if signal {
                db.create_attention_item(CreateAttentionItemInput {
                    work_item_id: None,
                    kind: worker_escalation::WORKER_BLOCKED_ATTENTION_KIND.into(),
                    title: "Worker needs direction".into(),
                    body_markdown: "An unresolved worker signal must survive restart.".into(),
                    execution_id: Some(execution_id.clone()),
                    status: None,
                    resolved_at: None,
                })
                .unwrap();
            } else {
                registry
                    .declare(&execution_id, "waiting for CI".into(), None, 1800, now)
                    .unwrap();
            }
            // Reconstruct the handler without any in-memory wait or worker state.
            let TestHarness {
                handler, pane, cube, ..
            } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
            let handler = handler
                .with_feature_flags(recovery_flags(workspace.path()))
                .with_wait_registry(Arc::new(crate::wait_registry::WaitRegistry::with_work_db(db.clone())))
                .with_recovery_liveness(Arc::new(FixedLiveness(RecoveryWorkerLiveness::Dead)));
            // With the flag on, an open blocker is recorded as blocked here
            // instead of held; `blocked_declarations` covers that.
            handler
                .feature_flags
                .set(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG, false)
                .unwrap();
            assert!(handler.wait_registry.active(&execution_id, now).is_none());
            let outcome = if automatic {
                handler
                    .finalize_automatic_pr_transition(
                        &execution_id,
                        PR.into(),
                        WorkerPrCompletionTarget::InReview,
                        "pr_recheck_metadata",
                    )
                    .await
            } else {
                handler
                    .finalize_pr_transition(
                        &execution_id,
                        PR.into(),
                        WorkerPrCompletionTarget::InReview,
                        "stop_conflict_cleared",
                    )
                    .await
            };
            assert!(db.get_execution(&execution_id).unwrap().status.is_live(), "{outcome:?}");
            let source = if automatic { "poller" } else { "bound_pr" };
            assert_eq!(
                handler
                    .metrics
                    .counter_value(&format!("completion_recovery.{source}.worker_wait.deferred")),
                Some(1)
            );
            assert!(pane.calls.lock().await.is_empty());
            assert!(cube.release_calls.lock().await.is_empty());
        }
    }
}

/// The poller labels its metadata-only finalize differently from the Stop
/// path so recovery accounting can tell them apart, but both must persist the
/// canonical `completion_source`, with recovery-only inference on or off.
#[tokio::test]
async fn poller_metadata_only_finalize_stores_the_canonical_completion_source() {
    for recovery_only in [true, false] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
        db.mark_execution_metadata_fix_confirmed(&execution_id).unwrap();
        let verifier = StubBranchVerifier::ok("boss/exec_parent");
        verifier.set_head_oid(Ok("old-head".into())).await;
        let flags = if recovery_only {
            recovery_flags(workspace.path())
        } else {
            legacy_inference_flags(workspace.path())
        };
        let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        let handler = handler
            .with_feature_flags(flags)
            .with_recovery_liveness(Arc::new(FixedLiveness(RecoveryWorkerLiveness::Dead)))
            .with_branch_verifier(verifier)
            .with_pr_state_checker(open_pr_checker())
            .with_merge_probe(Arc::new(FixedStateProbe(PrLifecycleState::Open(
                boss_observation_contracts::OpenPrStatus::clean(),
            ))))
            .with_max_review_cycles(0);

        let outcome = handler.recheck_for_pr(&execution_id).await;

        let execution = db.get_execution(&execution_id).unwrap();
        assert!(
            !execution.status.is_live(),
            "recovery_only={recovery_only}: {outcome:?}"
        );
        assert_eq!(
            execution.completion_source.as_deref(),
            Some(boss_protocol::execution_completion_source::METADATA_ONLY_FIX),
            "recovery_only={recovery_only}"
        );
    }
}

struct GatedConflictAfterCleanProbe {
    calls: std::sync::atomic::AtomicUsize,
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    proceed: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait]
impl MergeProbe for GatedConflictAfterCleanProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            return Ok(PrLifecycleProbe::builder()
                .url(url)
                .head_ref_oid("new-head")
                .state(PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus::clean()))
                .labels(Vec::new())
                .review(boss_observation_contracts::PrReviewState::Unknown)
                .in_merge_queue(false)
                .build());
        }
        if n == 1 {
            if let Some(entered) = self.entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            let proceed = self.proceed.lock().unwrap().take();
            if let Some(proceed) = proceed {
                let _ = proceed.await;
            }
        }
        Ok(PrLifecycleProbe::builder()
            .url(url)
            .head_ref_oid("new-head")
            .state(PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus {
                mergeability: boss_observation_contracts::OpenPrMergeability::Conflict,
                ..boss_observation_contracts::OpenPrStatus::clean()
            }))
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .in_merge_queue(false)
            .build())
    }
}

#[tokio::test]
async fn hold_during_conflict_probe_defers_before_stamp_or_failure() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), PR, "old-head");
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    let hold_registry = Arc::new(crate::hold_registry::HoldRegistry::new());
    let TestHarness {
        handler, pane, cube, ..
    } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_recovery_liveness(Arc::new(FixedLiveness(RecoveryWorkerLiveness::Dead)))
        .with_hold_registry(hold_registry.clone())
        .with_merge_probe(Arc::new(GatedConflictAfterCleanProbe {
            calls: std::sync::atomic::AtomicUsize::new(0),
            entered: std::sync::Mutex::new(Some(entered_tx)),
            proceed: std::sync::Mutex::new(Some(proceed_rx)),
        }))
        .with_max_review_cycles(0);
    let outcome_fut = handler.finalize_pr_transition(
        &execution_id,
        PR.into(),
        WorkerPrCompletionTarget::InReview,
        "pr_recheck",
    );
    tokio::pin!(outcome_fut);
    tokio::select! {
        biased;
        outcome = &mut outcome_fut => panic!("conflict verification returned before the gated probe: {outcome:?}"),
        _ = entered_rx => {}
    }
    hold_registry.hold(&execution_id, Some("inspection".into()), 0);
    proceed_tx.send(()).unwrap();
    let outcome = outcome_fut.await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "{outcome:?}"
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(execution.status.is_live());
    assert!(execution.pr_head_after.is_none());
    assert!(pane.calls.lock().await.is_empty());
    assert!(cube.release_calls.lock().await.is_empty());
}

#[tokio::test]
async fn mid_turn_undeclared_conflicting_revision_defers_before_conflict_failure() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), PR, "old-head");
    let states = active_states(&execution_id);
    states.apply_event(
        1,
        &boss_protocol::WorkerEvent::PreToolUse {
            session_id: "session".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::Value::Null,
        },
    );
    let TestHarness {
        handler, pane, cube, ..
    } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_live_worker_states(states.clone())
        .with_recovery_liveness(registry_liveness(&states))
        .with_merge_probe(Arc::new(ConflictingRecoveryProbe))
        .with_staged_pr_mid_turn_defer_secs(0);
    let outcome = handler
        .finalize_pr_transition(
            &execution_id,
            PR.into(),
            WorkerPrCompletionTarget::InReview,
            "pr_recheck",
        )
        .await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "{outcome:?}"
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(execution.status.is_live());
    assert!(execution.pr_head_after.is_none());
    assert_eq!(
        handler
            .metrics
            .counter_value("completion_recovery.poller.tool_in_flight.deferred"),
        Some(1)
    );
    assert!(pane.calls.lock().await.is_empty());
    assert!(cube.release_calls.lock().await.is_empty());
}

struct ConflictingRecoveryProbe;
#[async_trait]
impl MergeProbe for ConflictingRecoveryProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Ok(PrLifecycleProbe::builder()
            .url(url)
            .head_ref_oid("new-head")
            .state(PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus {
                mergeability: boss_observation_contracts::OpenPrMergeability::Conflict,
                ..boss_observation_contracts::OpenPrStatus::clean()
            }))
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .in_merge_queue(false)
            .build())
    }
}

struct UnavailableDescendants;
impl crate::background_children::BackgroundActivityProbe for UnavailableDescendants {
    fn live_delegated_descendant_count(&self, _: &str) -> Result<usize, String> {
        Err("descendant probe unavailable".into())
    }
}

#[tokio::test]
async fn descendant_probe_error_cannot_authorize_dead_worker_recovery() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    let TestHarness {
        handler, pane, cube, ..
    } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_feature_flags(recovery_flags(workspace.path()))
        .with_recovery_liveness(Arc::new(FixedLiveness(RecoveryWorkerLiveness::Dead)))
        .with_background_activity_probe(Arc::new(UnavailableDescendants));
    let outcome = handler
        .finalize_pr_transition(
            &execution_id,
            PR.into(),
            WorkerPrCompletionTarget::InReview,
            "pr_recheck",
        )
        .await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
        "{outcome:?}"
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    assert!(db.review_batches_for_cycle_root(&chore_id).unwrap().is_empty());
    assert_eq!(
        handler
            .metrics
            .counter_value("completion_recovery.poller.live_descendants.deferred"),
        Some(1)
    );
    assert!(pane.calls.lock().await.is_empty());
    assert!(cube.release_calls.lock().await.is_empty());
}

#[tokio::test]
async fn refused_base_does_not_park_or_fail_a_live_undeclared_run() {
    use crate::work::{FakePrStateChecker, PrBaseVerdict, PrOpenState};
    for target in [WorkerPrCompletionTarget::InReview, WorkerPrCompletionTarget::Done] {
        for enabled in [true, false] {
            let workspace = tempdir().unwrap();
            let (_dir, db, _, chore_id, execution_id) = fixture(workspace.path());
            let flags = recovery_flags(workspace.path());
            flags.set("pr_inference_recovery_only", enabled).unwrap();
            let states = active_states(&execution_id);
            let TestHarness { handler, pane, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
            let handler = handler
                .with_feature_flags(flags)
                .with_live_worker_states(states.clone())
                .with_recovery_liveness(registry_liveness(&states))
                .with_pr_state_checker(Arc::new(
                    FakePrStateChecker::always(PrOpenState::Open)
                        .with_base(PrBaseVerdict::Refused("feature/parent".into())),
                ));

            let outcome = handler
                .finalize_pr_transition(&execution_id, PR.into(), target, "stop_staged")
                .await;

            let attentions = db.list_attention_items(&execution_id).unwrap().len()
                + db.list_attention_items_for_work_item(&chore_id).unwrap().len();
            if enabled {
                assert!(
                    matches!(outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }),
                    "{target:?}: {outcome:?}"
                );
                assert!(db.get_execution(&execution_id).unwrap().status.is_live());
                assert!(pane.calls.lock().await.is_empty());
                assert_eq!(attentions, 0, "{target:?}");
            } else {
                assert!(
                    matches!(
                        outcome,
                        StopOutcome::PrBaseRefused { .. } | StopOutcome::MergedUnsupportedBaseRefused { .. }
                    ),
                    "rollback {target:?}: {outcome:?}"
                );
                assert_ne!(attentions, 0, "rollback {target:?}");
            }
        }
    }
}

#[tokio::test]
async fn cleared_signal_retirement_order_follows_the_recovery_switch() {
    for enabled in [true, false] {
        let workspace = tempdir().unwrap();
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (_dir, db, _, _, _, execution_id, attempt_id) = conflict_revision_fixture(workspace.path(), PR, head);
        let flags = recovery_flags(workspace.path());
        flags.set("pr_inference_recovery_only", enabled).unwrap();
        let states = active_states(&execution_id);
        let verifier = StubBranchVerifier::ok("boss/parent");
        verifier.set_head_oid(Ok(head.into())).await;
        verifier.set_fresh_head_oid(Ok(head.into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_feature_flags(flags)
            .with_live_worker_states(states.clone())
            .with_recovery_liveness(registry_liveness(&states))
            // The published head cannot be read, so the transition does not
            // complete whichever way the switch is set.
            .with_branch_verifier(super::conflict_delivery::published_verifier(
                verifier,
                Err("gh unavailable"),
            ))
            .with_merge_probe(Arc::new(RecoveryPrProbe {
                merged: false,
                queued: false,
                head,
            }));

        let outcome = handler.on_stop(&execution_id).await;

        assert!(db.get_execution(&execution_id).unwrap().status.is_live(), "{outcome:?}");
        let status = db.get_conflict_resolution(&attempt_id).unwrap().unwrap().status;
        assert_eq!(status == "succeeded", !enabled, "enabled={enabled}: {outcome:?}");
    }
}
