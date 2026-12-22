//! The submission gate against the design doc PR as GitHub reports it.

use super::*;

/// A design worker whose PR reads go to `checker`.
fn design_fixture_with(checker: Arc<dyn boss_work_db::PrStateChecker>) -> WorkerFixture {
    let fx = WorkerFixture::with_state(test_server_state_with_pr_state_checker(checker));
    fx.server_state
        .feature_flags
        .set("worker_terminal_protocol", false)
        .unwrap();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    into_design(fx.running())
}

fn open_pr_at(head: &str) -> Arc<dyn boss_work_db::PrStateChecker> {
    Arc::new(boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open).with_head_sha(head))
}

struct UnreadablePr;

impl boss_work_db::PrStateChecker for UnreadablePr {
    fn check(&self, pr_url: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
        anyhow::bail!("GitHub did not answer for {pr_url}")
    }
}

fn stored_plan(fx: &WorkerFixture) -> Option<boss_protocol::ProjectPlanRecord> {
    fx.server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
}

#[tokio::test]
async fn submission_binds_the_live_pr_head() {
    let fx = design_fixture_with(open_pr_at("live-head"));

    let (proposal, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, project_plan_payload()).await);

    assert_eq!(proposal.state, ProposalState::Applied);
    assert_eq!(stored_plan(&fx).unwrap().pr_head_sha.as_deref(), Some("live-head"));
}

#[tokio::test]
async fn submission_without_a_doc_pr_is_rejected_until_the_gate_is_switched_off() {
    let fx = design_fixture_with(open_pr_at("live-head"));
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&fx.work_item_id])
        .unwrap();

    let (rejected, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, project_plan_payload()).await);
    assert_eq!(rejected.state, ProposalState::Rejected);
    assert!(rejected.decision_reason.unwrap().contains("has no pull request"));
    assert!(stored_plan(&fx).is_none());

    fx.server_state
        .feature_flags
        .set(boss_feature_flags::PROJECT_PLAN_SUBMISSION_GATE_FLAG, false)
        .unwrap();
    let (accepted, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, project_plan_payload()).await);
    assert_eq!(accepted.state, ProposalState::Applied);
    assert_eq!(stored_plan(&fx).unwrap().review.round, 1);
}

#[tokio::test]
async fn an_unreadable_doc_pr_refuses_the_submission_without_recording_it() {
    let fx = design_fixture_with(Arc::new(UnreadablePr));

    let error = rejected(submit(&fx, ProposalKind::ProjectPlan, project_plan_payload()).await);

    assert_eq!(error.code, ProposalErrorCode::ValidationFailed);
    assert!(
        error.message.contains("could not read the design doc PR"),
        "{}",
        error.message
    );
    assert!(stored_plan(&fx).is_none());
}
