use super::*;

#[tokio::test]
async fn effort_escalation_auto_applies_updates_provenance_audit_and_releases_run() {
    let fx = WorkerFixture::new_running();
    assert!(
        fx.server_state.feature_flags.is_enabled("auto_apply_effort_escalation"),
        "auto_apply_effort_escalation must default ON",
    );
    let reason = "requires cross-subsystem allocation, probe scheduling, and CLI controls";
    let (proposal, already_submitted) = submitted(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "large", "reason": reason}),
        )
        .await,
    );
    assert!(!already_submitted);
    assert_eq!(proposal.state, ProposalState::Applied);
    let decision = proposal
        .decision_reason
        .as_deref()
        .expect("proposal response must tell the worker the new level applies on next dispatch");
    assert!(decision.contains("large"), "got: {decision}");
    assert!(decision.contains("next dispatch"), "got: {decision}");

    // Work item updated with provenance.
    let WorkItem::Chore(task) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Large));
    assert_eq!(task.effort_matched_rule.as_deref(), Some("worker escalation"));
    assert_eq!(task.effort_reasons.as_deref(), Some(reason));

    // Audit row recorded.
    let escalations = fx
        .server_state
        .work_db
        .list_effort_escalations_for_product(&task.product_id, None)
        .unwrap();
    assert_eq!(escalations.len(), 1);
    assert_eq!(escalations[0].work_item_id, fx.work_item_id);
    assert_eq!(escalations[0].new_level, boss_protocol::EffortLevel::Large);

    // Run released — does not sit idle holding a slot.
    let exec = fx.server_state.work_db.get_execution(&fx.execution_id).unwrap();
    assert_eq!(
        exec.status,
        ExecutionStatus::Cancelled,
        "accepted effort escalation must release the live execution so it does not sit idle",
    );
    assert!(
        exec.cube_lease_id.is_none(),
        "released execution must clear its cube lease binding",
    );
    let executions = fx.server_state.work_db.list_executions(Some(&fx.work_item_id)).unwrap();
    assert!(
        executions
            .iter()
            .any(|e| e.id != fx.execution_id && e.status == ExecutionStatus::Ready),
        "autostart work item must have a ready successor for next dispatch; got {executions:?}",
    );
    let items = fx.server_state.work_db.list_attention_items(&fx.execution_id).unwrap();
    assert!(
        items
            .iter()
            .all(|i| i.kind != boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND),
        "no open worker_escalation attention should remain; got {items:?}",
    );
}

#[tokio::test]
async fn effort_escalation_max_honours_level_and_publishes_prominent_notice() {
    let fx = WorkerFixture::new_running();
    let WorkItem::Chore(before) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    let push_session = "push-listener-max";
    let push_sink = make_session_sink();
    fx.server_state
        .topic_broker
        .register_session(push_session, push_sink.clone())
        .await;
    fx.server_state
        .topic_broker
        .subscribe(push_session, &[boss_protocol::work_product_topic(&before.product_id)])
        .await;

    let reason = "needs planning-grade redesign across engine, protocol, and CLI";
    let (proposal, _) = submitted(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "max", "reason": reason}),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    assert!(
        proposal
            .decision_reason
            .as_deref()
            .is_some_and(|d| d.contains("max") && d.contains("next dispatch")),
    );

    let WorkItem::Chore(after) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(after.effort_level, Some(boss_protocol::EffortLevel::Max));
    assert_eq!(after.effort_matched_rule.as_deref(), Some("worker escalation"));
    assert_eq!(after.effort_reasons.as_deref(), Some(reason));

    // Prominent notice published live to frontends.
    push_sink.close();
    let mut saw_max_notice = false;
    while let Some(frame) = push_sink.next().await {
        if let FrontendEvent::AttentionItemCreated { item } = frame.payload
            && item.kind == boss_engine_storage_values::attention_kinds::EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND
        {
            assert!(item.title.contains("max"));
            assert!(item.body_markdown.contains(reason));
            saw_max_notice = true;
        }
    }
    assert!(
        saw_max_notice,
        "escalation to `max` must publish a prominent AttentionItemCreated notice",
    );

    // Run still released cleanly.
    assert_eq!(
        fx.server_state.work_db.get_execution(&fx.execution_id).unwrap().status,
        ExecutionStatus::Cancelled,
    );
}

#[tokio::test]
async fn effort_escalation_flag_off_restores_prior_attention_and_keeps_run_live() {
    let fx = WorkerFixture::new_running();
    fx.server_state
        .feature_flags
        .set("auto_apply_effort_escalation", false)
        .unwrap();

    let (proposal, _) = submitted(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "large", "reason": "flag off check"}),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    assert!(
        proposal.decision_reason.is_none(),
        "with flag off, prior behaviour leaves decision_reason unset",
    );

    let WorkItem::Chore(task) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert!(
        task.effort_level.is_none(),
        "with flag off, effort_level must not be auto-updated",
    );
    assert!(
        fx.server_state
            .work_db
            .list_effort_escalations_for_product(&task.product_id, None)
            .unwrap()
            .is_empty(),
        "with flag off, effort_escalations table must stay untouched",
    );

    let items = fx.server_state.work_db.list_attention_items(&fx.execution_id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| {
                i.kind == boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND
                    && i.status == "open"
            })
            .count(),
        1,
        "with flag off, open worker_escalation attention must be filed; got {items:?}",
    );
    assert!(
        fx.server_state
            .work_db
            .get_execution(&fx.execution_id)
            .unwrap()
            .status
            .is_live(),
        "with flag off, execution stays live awaiting manual ack",
    );
}
