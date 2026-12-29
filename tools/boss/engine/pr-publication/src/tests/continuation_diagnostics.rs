use super::continuation::now_epoch_secs;
use super::*;
use boss_work_db::test_support::TraceLog;
use boss_work_db::{CiContinuationState, WorkerPrCompletionTarget};

#[tokio::test]
async fn a_green_hold_logs_each_refusal_once_and_recovers_when_the_writer_finishes() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let writer = f.execution(ExecutionKind::RevisionImplementation, ExecutionStatus::Running);
    let logs = TraceLog::default();
    let _guard = logs.install();
    for _ in 0..2 {
        f.observe(Some(green("a")), now_epoch_secs()).await;
    }
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
    assert_eq!(logs.count(&["CI continuation held", "WriterActive", "head=\"a\""]), 1);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&writer],
        )
        .unwrap();
    let report = f.observe(Some(green("a")), now_epoch_secs()).await;
    assert_eq!(report.review_due.len(), 1);
    assert_eq!(f.hold(), Some(CiContinuationState::Satisfied));
}

#[tokio::test]
async fn a_green_card_with_incomplete_checks_explains_why_it_cannot_release() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = TraceLog::default();
    let _guard = logs.install();
    let mut passing = green("a");
    passing.ci_checks.as_mut().unwrap().completeness = CiCompleteness::Incomplete {
        reason: "rollup pagination or head identity did not prove completeness".to_owned(),
    };
    for _ in 0..2 {
        f.observe(Some(passing.clone()), now_epoch_secs()).await;
    }
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
    assert_eq!(
        logs.count(&["CI continuation held", "checks_incomplete", "head=\"a\""]),
        1
    );
    assert!(logs.has(&["rollup pagination or head identity did not prove completeness"]));
    let report = f.observe(Some(green("a")), now_epoch_secs()).await;
    assert_eq!(report.review_due.len(), 1);
}

#[tokio::test]
async fn new_heads_and_different_refusals_are_reported_without_repeating_old_reasons() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let writer = f.execution(ExecutionKind::RevisionImplementation, ExecutionStatus::Running);
    let logs = TraceLog::default();
    let _guard = logs.install();
    f.observe(Some(green("a")), now_epoch_secs()).await;
    // The same head gets a distinct explanation when the card is blocked.
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'blocked' WHERE id = ?1", [&f.task_id])
        .unwrap();
    f.observe(Some(green("a")), now_epoch_secs()).await;
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&f.task_id])
        .unwrap();
    f.observe(Some(green("a")), now_epoch_secs()).await;
    f.observe(Some(green("b")), now_epoch_secs()).await;
    f.observe(Some(green("b")), now_epoch_secs()).await;
    assert_eq!(logs.count(&["CI continuation held", "WriterActive", "head=\"a\""]), 1);
    assert_eq!(
        logs.count(&["CI continuation held", "CardNotActive(Blocked)", "head=\"a\""]),
        1
    );
    assert_eq!(logs.count(&["CI continuation held", "WriterActive", "head=\"b\""]), 1);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', pr_head_after = 'b' WHERE id = ?1",
            [&writer],
        )
        .unwrap();
    f.observe(Some(green("b")), now_epoch_secs()).await;
    assert_eq!(logs.count(&["CI continuation held", "LaterWriter", "head=\"b\""]), 1);
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
}

#[tokio::test]
async fn missing_probes_and_missing_required_contexts_are_visible() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = TraceLog::default();
    let _guard = logs.install();
    for _ in 0..2 {
        f.observe(None, now_epoch_secs()).await;
    }
    assert_eq!(logs.count(&["CI continuation held", "probe_absent", "head=\"a\""]), 1);
    *f.github.base.responses.lock().unwrap() = (protected(&["build", "missing-build"]), json!([]));
    for _ in 0..2 {
        f.observe(Some(green("a")), now_epoch_secs()).await;
    }
    assert_eq!(
        logs.count(&["CI continuation held", "required_checks_verdict:Pending", "head=\"a\""]),
        1
    );
    assert!(logs.has(&["missing-build"]));
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_a_target_read_does_not_silently_lose_the_hold() {
    let f = Fixture::delivered_ahead_of_ci(WorkerPrCompletionTarget::PendingReview);
    let logs = TraceLog::default();
    let _guard = logs.install();
    *f.github.broken_read.lock().unwrap() = Some(("target", None));
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), f.observe(Some(green("a")), now_epoch_secs()))
                .await
                .is_err()
        );
    }
    assert_eq!(
        logs.count(&["CI continuation held", "required_checks_evaluation_cancelled"]),
        1
    );
    assert_eq!(f.hold(), Some(CiContinuationState::Waiting));
    *f.github.broken_read.lock().unwrap() = None;
    assert_eq!(f.observe(Some(green("a")), now_epoch_secs()).await.review_due.len(), 1);
}
