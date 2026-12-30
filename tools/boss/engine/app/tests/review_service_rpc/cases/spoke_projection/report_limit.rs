//! A remote run refused at the completion-report limit ends like a local one.

use super::*;

/// The hub refuses the report, tells the spoke it may be repeated after a
/// send-back, and ends the run without hearing from the worker again.
#[tokio::test]
async fn a_remote_run_refused_at_the_limit_is_ended_by_the_hub() {
    let mut fx = Fixture::new(boss_engine_completion::PrStatus::None);
    fx.state.work_db.use_up_run_reports_for_test(&fx.execution_id).unwrap();
    fx.receive_done("over", json!({"outcome": "blocked", "summary": "Cannot report"}));
    fx.projector().drain().await;

    let decision = fx.wire.decisions().pop().expect("refusal decision");
    assert_eq!(decision.code, ResultCode::Rejected as i32);
    let result: Value = serde_json::from_slice(&decision.result_json).unwrap();
    assert_eq!(result["code"], "rate_limited", "{result}");
    assert_eq!(result["retryable"], true, "{result}");
    assert!(!decision.reason.contains("propose done"), "{}", decision.reason);

    eventually("the hub to end the refused run", || is_terminal(&fx)).await;
    let open = fx
        .state
        .work_db
        .list_operator_questions(&fx.work_item_id)
        .unwrap()
        .into_iter()
        .filter(|question| question.status == boss_protocol::OperatorQuestionStatus::Open)
        .count();
    assert_eq!(open, 1);
}

/// The remote run's finished work is accepted, not discarded.
#[tokio::test]
async fn a_remote_run_with_a_valid_deliverable_reaches_review_at_the_limit() {
    let mut fx = delivered_with_a_resolvable_pr();
    boss_engine_completion::tests::report_pr_created(&fx.state.work_db, &fx.execution_id, PR_URL);
    fx.state.work_db.use_up_run_reports_for_test(&fx.execution_id).unwrap();
    fx.receive_done("over", queued_done());
    fx.projector().drain().await;
    eventually("the refused delivery to reach review", || is_terminal(&fx)).await;
    assert_eq!(
        fx.state.work_db.get_execution(&fx.execution_id).unwrap().status,
        boss_protocol::ExecutionStatus::Completed
    );
    assert_eq!(
        fx.state.work_db.task_pr_url(&fx.work_item_id).unwrap().as_deref(),
        Some(PR_URL)
    );
}
