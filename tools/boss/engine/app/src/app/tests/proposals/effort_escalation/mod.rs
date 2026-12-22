use crate::app::test_api::proposal_prelude::*;
use boss_protocol::ProposalKind;
use serde_json::json;

#[tokio::test]
async fn effort_escalation_flag_on_apply_then_flag_off_rederive_still_releases() {
    let fx = WorkerFixture::new_running();
    assert!(fx.server_state.feature_flags.is_enabled("auto_apply_effort_escalation"));
    // Persist acceptance without running after-ack teardown, as before a crash.
    let payload = json!({"requested_level": "large", "reason": "applied then kill-switch"}).to_string();
    let proposal = fx
        .server_state
        .work_db
        .submit_worker_proposal_with_apply_flags(
            boss_work_db::SubmitWorkerProposalInput {
                execution_id: &fx.execution_id,
                work_item_id: &fx.work_item_id,
                kind: ProposalKind::EffortEscalation,
                payload_json: &payload,
                idempotency_key: "recovery-after-flag-toggle",
            },
            boss_work_db::ProposalApplyFlags {
                auto_apply_effort_escalation: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap()
        .proposal;
    assert!(
        fx.server_state
            .work_db
            .get_execution(&fx.execution_id)
            .unwrap()
            .status
            .is_live()
    );
    assert!(
        proposal.applied_ref.as_deref().is_some_and(|r| r.starts_with("esc_")),
        "flag-on apply stores an effort_escalations applied_ref; got {:?}",
        proposal.applied_ref,
    );
    fx.server_state
        .feature_flags
        .set("auto_apply_effort_escalation", false)
        .unwrap();
    let rederived =
        crate::app::proposals::Accepted::rederive(&fx.server_state.inner, &fx.server_state.work_db, proposal.clone());
    let accepted = rederived.expect("durable effort application must still owe release after the flag is disabled");
    let (ack, delivered) = tokio::sync::oneshot::channel();
    ack.send(true).unwrap();
    accepted.finish(delivered).await;
    assert_eq!(
        fx.server_state.work_db.get_execution(&fx.execution_id).unwrap().status,
        ExecutionStatus::Cancelled
    );
}
