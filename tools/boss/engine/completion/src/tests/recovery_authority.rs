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
    async fn enqueue(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        repo_remote_url: &str,
        pr_url: &str,
        review_pool_size: usize,
    ) -> anyhow::Result<crate::work::ReviewBatchDispatch> {
        self.alive.store(true, Ordering::Release);
        let input = crate::review_batch_input_from_metadata(
            db,
            work_item_id,
            pr_url,
            serde_json::json!({
                "baseRefOid": "base-sha",
                "headRefOid": "head-sha",
                "files": [{"path": "src/lib.rs"}],
                "additions": 12,
                "deletions": 3
            }),
        )?;
        db.create_pre_merge_review_batch_for_pool(input, repo_remote_url, review_pool_size)
    }
}

#[tokio::test]
async fn final_transition_rechecks_liveness_after_external_io() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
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
    assert_eq!(
        metrics.counter_value("completion_recovery.poller.worker_active.deferred"),
        None,
        "a declaration is explicit authority, not a recovery",
    );
}
