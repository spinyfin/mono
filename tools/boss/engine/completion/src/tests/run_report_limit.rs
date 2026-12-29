//! A run whose completion report was refused at the limit must end without any
//! further step from its worker.

use super::*;
use crate::run_report_limit::{REPORT_LIMIT_DEADLINE_SECS, ReportLimitOutcome};
use boss_protocol::{ExecutionStatus, OperatorQuestionStatus, ProposalErrorCode, ProposalKind};

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/7001";

struct LimitedRun {
    harness: TestHarness,
    flags: Arc<crate::feature_flags::FeatureFlagsStore>,
    chore_id: String,
    execution_id: String,
    _dirs: [TempDir; 3],
}

impl LimitedRun {
    fn new() -> Self {
        let workspace = tempdir().unwrap();
        let (db_dir, db, _, chore_id, execution_id) = fixture_running(workspace.path());
        let flags_dir = tempdir().unwrap();
        let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
            flags_dir.path().join("feature-flags.toml"),
        ));
        let harness = Self::handler(db, &flags, &execution_id);
        Self {
            harness,
            flags,
            chore_id,
            execution_id,
            _dirs: [workspace, db_dir, flags_dir],
        }
    }

    fn handler(
        db: Arc<WorkDb>,
        flags: &Arc<crate::feature_flags::FeatureFlagsStore>,
        execution_id: &str,
    ) -> TestHarness {
        let mut harness = TestHarness::new(db, StubPrDetector::ok(Some(PR_URL)));
        harness.handler =
            harness
                .handler
                .with_feature_flags(flags.clone())
                .with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
                    execution_id,
                    &BranchNaming::BossExecPrefix,
                    None,
                )));
        harness
    }

    /// Everything the old process held in memory is gone.
    fn restart_engine(&mut self) {
        let db = self.harness.handler.work_db.clone();
        self.harness = Self::handler(db, &self.flags, &self.execution_id);
    }

    fn db(&self) -> &WorkDb {
        &self.harness.handler.work_db
    }

    /// Spend the allowance, then have one more report refused.
    fn refuse(&self, payload: serde_json::Value) {
        self.db().use_up_run_reports_for_test(&self.execution_id).unwrap();
        let refusal = self
            .db()
            .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                execution_id: &self.execution_id,
                work_item_id: &self.chore_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload.to_string(),
                idempotency_key: "refused",
            })
            .unwrap()
            .expect_err("the report is past the limit");
        assert_eq!(refusal.code, ProposalErrorCode::RateLimited);
    }

    async fn settle(&self) -> ReportLimitOutcome {
        self.harness
            .handler
            .settle_run_at_report_limit(&self.execution_id)
            .await
    }

    async fn sweep(&self) -> crate::pending_finalize::PendingFinalizeSweepOutcome {
        self.harness.handler.sweep_pending_finalizes(i64::MAX).await
    }

    fn status(&self) -> ExecutionStatus {
        self.db().get_execution(&self.execution_id).unwrap().status
    }

    fn open_questions(&self) -> usize {
        self.db()
            .list_operator_questions(&self.chore_id)
            .unwrap()
            .iter()
            .filter(|question| question.status == OperatorQuestionStatus::Open)
            .count()
    }

    async fn assert_ended_with_one_question(&self) {
        assert!(self.status().is_terminal(), "{:?}", self.status());
        assert_eq!(self.open_questions(), 1);
        assert_eq!(self.harness.pane.calls.lock().await.len(), 1, "the slot is released");
        assert!(
            self.db()
                .pending_run_report_limit(&self.execution_id)
                .unwrap()
                .is_none()
        );
    }
}

fn delivered() -> serde_json::Value {
    serde_json::json!({"outcome": "delivered", "summary": "the work is in the PR"})
}

fn blocked() -> serde_json::Value {
    serde_json::json!({"outcome": "blocked", "summary": "cannot report the finished work"})
}

#[tokio::test]
async fn a_valid_deliverable_is_accepted_at_the_limit() {
    let run = LimitedRun::new();
    report_pr_created(run.db(), &run.execution_id, PR_URL);
    run.refuse(delivered());
    assert_eq!(run.settle().await, ReportLimitOutcome::Ended);
    assert_eq!(run.status(), ExecutionStatus::Completed);
    assert_eq!(run.db().task_pr_url(&run.chore_id).unwrap().as_deref(), Some(PR_URL));
    assert_eq!(run.open_questions(), 0);
}

#[tokio::test]
async fn a_report_without_its_pull_request_ends_with_a_question() {
    let run = LimitedRun::new();
    run.refuse(delivered());
    assert_eq!(run.settle().await, ReportLimitOutcome::Ended);
    run.assert_ended_with_one_question().await;
    // Settling again changes nothing.
    assert_eq!(run.settle().await, ReportLimitOutcome::NothingPending);
    run.assert_ended_with_one_question().await;
}

/// The incident: the worker fell back to `propose blocked`, whose attention
/// holds back every other backstop, and then went quiet.
#[tokio::test]
async fn an_unanswered_blocked_signal_does_not_keep_the_run_alive() {
    let mut run = LimitedRun::new();
    run.refuse(blocked());
    run.db()
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &run.execution_id,
            work_item_id: &run.chore_id,
            kind: ProposalKind::Blocked,
            payload_json: r#"{"reason":"the report was refused"}"#,
            idempotency_key: "fallback",
        })
        .unwrap()
        .unwrap();
    // The engine restarts before it could act, and the worker does nothing.
    run.restart_engine();
    let outcome = run.sweep().await;
    assert_eq!((outcome.limits_settled, outcome.limits_still_pending), (1, 0));
    run.assert_ended_with_one_question().await;
}

/// While the check cannot be made the run is retried, but not past the
/// deadline, and even if no report can be recorded for it.
#[tokio::test]
async fn a_check_that_never_completes_still_ends_the_run_at_the_deadline() {
    let run = LimitedRun::new();
    report_pr_created(run.db(), &run.execution_id, PR_URL);
    run.refuse(delivered());
    run.db()
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_reports BEFORE INSERT ON worker_proposals
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END;",
        )
        .unwrap();
    assert_eq!(run.sweep().await.limits_still_pending, 1);
    assert!(run.status().is_live());
    run.db()
        .backdate_run_report_limit_for_test(&run.execution_id, REPORT_LIMIT_DEADLINE_SECS)
        .unwrap();
    assert_eq!(run.sweep().await.limits_settled, 1);
    run.assert_ended_with_one_question().await;
}

#[tokio::test]
async fn concurrent_settle_attempts_ask_one_question() {
    let run = LimitedRun::new();
    run.refuse(blocked());
    tokio::join!(run.settle(), run.settle(), run.sweep());
    run.assert_ended_with_one_question().await;
}

#[tokio::test]
async fn an_operator_hold_defers_the_end_until_it_is_released() {
    let run = LimitedRun::new();
    run.refuse(blocked());
    run.harness.handler.hold_registry.hold(&run.execution_id, None, 0);
    run.db()
        .backdate_run_report_limit_for_test(&run.execution_id, REPORT_LIMIT_DEADLINE_SECS * 2)
        .unwrap();
    assert_eq!(run.settle().await, ReportLimitOutcome::Waiting);
    assert!(run.status().is_live());
    run.harness.handler.hold_registry.release(&run.execution_id);
    assert_eq!(run.settle().await, ReportLimitOutcome::Ended);
    run.assert_ended_with_one_question().await;
}

#[tokio::test]
async fn with_the_flag_off_the_run_is_left_alone() {
    let run = LimitedRun::new();
    run.refuse(blocked());
    run.flags
        .set(boss_feature_flags::RUN_REPORT_LIMIT_RESOLUTION_FLAG, false)
        .unwrap();
    assert_eq!(run.settle().await, ReportLimitOutcome::NothingPending);
    run.sweep().await;
    assert!(run.status().is_live());
}

fn make_progression_run(run: &mut LimitedRun) {
    run.db()
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
            [&run.execution_id],
        )
        .unwrap();
}

#[tokio::test]
async fn a_progression_run_at_the_limit_is_accepted_with_a_criterion() {
    let mut run = LimitedRun::new();
    make_progression_run(&mut run);
    run.refuse(blocked());
    assert_eq!(run.settle().await, ReportLimitOutcome::Ended);
    run.assert_ended_with_one_question().await;
    let WorkItem::Chore(task) = run.db().get_work_item(&run.chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
}

#[tokio::test]
async fn a_progression_run_at_the_limit_fallback_opens_a_question() {
    let mut run = LimitedRun::new();
    make_progression_run(&mut run);
    run.refuse(blocked());
    // Force the normal blocked declaration to fail so the direct-end fallback runs.
    run.db()
        .connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_more_reports BEFORE INSERT ON worker_proposals
             BEGIN SELECT RAISE(ABORT, 'simulated proposal failure'); END;",
        )
        .unwrap();
    assert_eq!(run.settle().await, ReportLimitOutcome::Ended);
    assert_eq!(run.status(), ExecutionStatus::Failed);
    run.assert_ended_with_one_question().await;
    let WorkItem::Chore(task) = run.db().get_work_item(&run.chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
}

#[tokio::test]
async fn a_closed_unmerged_pr_at_the_limit_ends_with_a_question() {
    let mut run = LimitedRun::new();
    report_pr_created(run.db(), &run.execution_id, PR_URL);
    run.refuse(delivered());
    // Simulate the delivered declaration already being applied so the ordinary
    // pending-declaration sweep runs before the report-limit sweep.
    run.db()
        .submit_worker_proposal_with_verified_ci(
            crate::work::SubmitWorkerProposalInput {
                execution_id: &run.execution_id,
                work_item_id: &run.chore_id,
                kind: ProposalKind::RunDone,
                payload_json: &delivered().to_string(),
                idempotency_key: "engine:applied-before-sweep",
            },
            None,
            &|_| false,
            boss_work_db::ProposalApplyFlags {
                engine_report_at_limit: true,
                ..crate::proposal_flags::proposal_apply_flags(&run.flags)
            },
            Ok(None),
        )
        .unwrap()
        .unwrap();
    let db = run.harness.handler.work_db.clone();
    let mut harness = LimitedRun::handler(db, &run.flags, &run.execution_id);
    harness.handler = harness
        .handler
        .with_pr_state_checker(Arc::new(crate::work::FakePrStateChecker::always(
            crate::work::PrOpenState::ClosedUnmerged,
        )));
    run.harness = harness;

    let outcome = run.sweep().await;
    assert_eq!(outcome.finalized, 1);
    run.assert_ended_with_one_question().await;

    // Replay after an engine restart changes nothing.
    let db = run.harness.handler.work_db.clone();
    let mut harness = LimitedRun::handler(db, &run.flags, &run.execution_id);
    harness.handler = harness
        .handler
        .with_pr_state_checker(Arc::new(crate::work::FakePrStateChecker::always(
            crate::work::PrOpenState::ClosedUnmerged,
        )));
    run.harness = harness;
    assert_eq!(run.settle().await, ReportLimitOutcome::NothingPending);
    let replay = run.sweep().await;
    assert_eq!((replay.finalized, replay.limits_settled), (0, 0));
    assert_eq!(run.open_questions(), 1);
    assert!(run.status().is_terminal());
}
