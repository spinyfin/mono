use super::*;
use boss_work_db::deferred_scope_owner_gate::{
    CHOICE_ACCEPT_PERMANENTLY, CHOICE_DO_THE_REST, CHOICE_SHIP_AND_FOLLOWUP,
};

#[tokio::test]
async fn major_deferred_scope_is_routed_to_an_owner_question() {
    let fx = WorkerFixture::new_running();

    let (proposal, already_submitted) = submitted(
        submit(
            &fx,
            ProposalKind::DeferredScope,
            json!({
                "category": "later",
                "summary": "97 of 102 comparison slots remain unfilled",
                "reason": "revises the two-per-skill coverage requirement",
            }),
        )
        .await,
    );
    assert!(!already_submitted);
    assert_eq!(proposal.state, ProposalState::Applied);
    assert!(
        proposal.applied_ref.as_deref().is_some_and(|r| r.starts_with("oq_")),
        "major deferral must route to an owner question; got {:?}",
        proposal.applied_ref
    );

    let WorkItem::Chore(task) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let question = task
        .operator_question
        .expect("originating item must project the owner question");
    let boss_protocol::OperatorAnswerType::MultipleChoice { choices, .. } = &question.answer_type else {
        panic!("expected MultipleChoice");
    };
    assert_eq!(
        choices,
        &vec![
            CHOICE_DO_THE_REST.to_owned(),
            CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
            CHOICE_ACCEPT_PERMANENTLY.to_owned(),
        ]
    );
    let followups_before: Vec<_> = fx
        .server_state
        .work_db
        .list_tasks(&task.product_id, None, None, false)
        .unwrap()
        .into_iter()
        .filter(|t| {
            t.created_via
                .starts_with(boss_protocol::CREATED_VIA_DEFERRED_SCOPE_PREFIX)
        })
        .collect();
    assert!(
        followups_before.is_empty(),
        "no automatic follow-up for major deferrals"
    );
}
