use super::*;
use boss_feature_flags::MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG;
use boss_work_db::deferred_scope_owner_gate::{
    CHOICE_ACCEPT_PERMANENTLY, CHOICE_DO_THE_REST, CHOICE_SHIP_AND_FOLLOWUP,
};

#[tokio::test]
async fn major_deferred_scope_flag_defaults_on_and_kill_switch_restores_candidate_routing_at_runtime() {
    let spec = boss_feature_flags::REGISTRY
        .iter()
        .find(|spec| spec.name == MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG)
        .expect("major_deferred_scope_owner_gate must be listed in REGISTRY for `bossctl flags`");
    assert!(spec.default_enabled, "major_deferred_scope_owner_gate must default ON");

    let fx = WorkerFixture::new_running();
    assert!(
        fx.server_state
            .feature_flags
            .is_enabled(MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG),
        "flag must be enabled by default in FeatureFlagsStore"
    );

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
        "default-ON gate must route major deferral to an owner question; got {:?}",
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
    assert!(followups_before.is_empty(), "no automatic follow-up when gate is ON");

    // Flip the owner gate OFF and verify later work reaches candidate review
    // without restarting the engine or automatically creating a task.
    fx.server_state
        .feature_flags
        .set(MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG, false)
        .unwrap();
    let (flag_off_proposal, already_submitted) = submitted(
        submit(
            &fx,
            ProposalKind::DeferredScope,
            json!({
                "category": "later",
                "summary": "90 of 100 entries deferred",
                "reason": "kill switch test",
            }),
        )
        .await,
    );
    assert!(!already_submitted);
    assert_eq!(flag_off_proposal.state, ProposalState::Applied);
    let followups_after: Vec<_> = fx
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
    assert!(followups_after.is_empty(), "later work must not auto-create a task");
    let candidate_id = flag_off_proposal.applied_ref.expect("candidate reference");
    let candidate = fx
        .server_state
        .work_db
        .get_candidate(&candidate_id)
        .unwrap()
        .expect("later declaration must be stored for candidate review");
    assert_eq!(candidate.state, "unreviewed");
    assert_eq!(candidate.name, "Deferred: 90 of 100 entries deferred");
}
