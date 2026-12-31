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
async fn effort_escalation_covered_by_stored_effort_releases_run_without_changing_effort() {
    let fx = WorkerFixture::new_running();
    fx.server_state
        .work_db
        .update_work_item(
            &fx.work_item_id,
            boss_protocol::WorkItemPatch {
                effort_level: Some("large".to_owned()),
                effort_matched_rule: Some("human override".to_owned()),
                effort_reasons: Some("owner raised effort".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    fx.server_state
        .work_db
        .record_execution_launch_config(
            &fx.execution_id,
            "claude",
            "sonnet",
            Some(boss_protocol::EffortLevel::Small),
        )
        .unwrap();

    let (proposal, _) = submitted(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "large", "reason": "needs large"}),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    let decision = proposal.decision_reason.as_deref().unwrap_or_default();
    assert!(decision.contains("re-dispatch at `large`"), "got: {decision}");

    let WorkItem::Chore(task) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Large));
    assert_eq!(task.effort_matched_rule.as_deref(), Some("human override"));
    assert_eq!(task.effort_reasons.as_deref(), Some("owner raised effort"));
    assert!(
        fx.server_state
            .work_db
            .list_effort_escalations_for_product(&task.product_id, None)
            .unwrap()
            .is_empty(),
    );
    assert_eq!(
        fx.server_state.work_db.get_execution(&fx.execution_id).unwrap().status,
        ExecutionStatus::Cancelled,
    );
    let executions = fx.server_state.work_db.list_executions(Some(&fx.work_item_id)).unwrap();
    assert!(
        executions
            .iter()
            .any(|e| e.id != fx.execution_id && e.status == ExecutionStatus::Ready),
        "got {executions:?}",
    );
}

#[tokio::test]
async fn effort_escalation_max_from_small_records_request_and_keeps_run_live() {
    let fx = WorkerFixture::new_running();
    assert!(
        fx.server_state
            .feature_flags
            .is_enabled("worker_effort_escalation_caps_at_large"),
        "worker_effort_escalation_caps_at_large must default ON",
    );
    fx.server_state
        .work_db
        .update_work_item(
            &fx.work_item_id,
            boss_protocol::WorkItemPatch {
                effort_level: Some("small".to_owned()),
                effort_matched_rule: Some("rule 7 (short desc fallback)".to_owned()),
                effort_reasons: Some("initial estimate".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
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
            .is_some_and(|d| d.contains("`max` can only be set by a human") && d.contains("current level")),
        "got {:?}",
        proposal.decision_reason,
    );

    let WorkItem::Chore(after) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(after.effort_level, Some(boss_protocol::EffortLevel::Small));
    assert_eq!(
        after.effort_matched_rule.as_deref(),
        Some("rule 7 (short desc fallback)")
    );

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
        "unapplied max must publish a prominent AttentionItemCreated notice",
    );

    assert_eq!(
        fx.server_state.work_db.get_execution(&fx.execution_id).unwrap().status,
        ExecutionStatus::Running,
        "max request must not cancel and re-dispatch the running execution",
    );
}

#[tokio::test]
async fn effort_escalation_max_from_large_records_request_and_keeps_run_live() {
    let fx = WorkerFixture::new_running();
    fx.server_state
        .work_db
        .update_work_item(
            &fx.work_item_id,
            boss_protocol::WorkItemPatch {
                effort_level: Some("large".to_owned()),
                effort_matched_rule: Some("worker escalation".to_owned()),
                effort_reasons: Some("prior escalation".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    fx.server_state
        .work_db
        .record_execution_launch_config(
            &fx.execution_id,
            "claude",
            "opus",
            Some(boss_protocol::EffortLevel::Large),
        )
        .unwrap();

    let (proposal, _) = submitted(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "max", "reason": "same conflict still needs max"}),
        )
        .await,
    );
    assert_eq!(proposal.state, ProposalState::Applied);
    let WorkItem::Chore(after) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(after.effort_level, Some(boss_protocol::EffortLevel::Large));
    assert_eq!(
        fx.server_state.work_db.get_execution(&fx.execution_id).unwrap().status,
        ExecutionStatus::Running,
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

#[tokio::test]
async fn effort_escalation_flag_off_submit_then_flag_on_replay_does_not_release() {
    let fx = WorkerFixture::new_running();
    fx.server_state
        .feature_flags
        .set("auto_apply_effort_escalation", false)
        .unwrap();
    let payload = json!({"requested_level": "large", "reason": "flag toggle replay"});
    let (first, _) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(
                &fx.execution_id,
                ProposalKind::EffortEscalation,
                payload.clone(),
                "esc-toggle",
            ),
        )
        .await,
    );
    assert!(
        first.applied_ref.as_deref().is_some_and(|r| r.starts_with("attn_")),
        "flag-off submit stores an attention applied_ref; got {:?}",
        first.applied_ref,
    );

    fx.server_state
        .feature_flags
        .set("auto_apply_effort_escalation", true)
        .unwrap();
    let (replay, already) = submitted(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            submit_request_keyed(&fx.execution_id, ProposalKind::EffortEscalation, payload, "esc-toggle"),
        )
        .await,
    );
    assert!(already, "same idempotency key must replay");
    assert_eq!(replay.id, first.id);
    let WorkItem::Chore(task) = fx.server_state.work_db.get_work_item(&fx.work_item_id).unwrap() else {
        panic!("expected chore");
    };
    assert!(
        task.effort_level.is_none(),
        "replay of an attention-only proposal must not change effort",
    );
    assert!(
        fx.server_state
            .work_db
            .get_execution(&fx.execution_id)
            .unwrap()
            .status
            .is_live(),
        "replay after enabling auto-apply must not cancel the still-live run",
    );
}

/// Fix-and-retry is the documented remediation, so it has to actually work
/// within the same run.
#[tokio::test]
async fn a_worker_can_fix_and_retry_after_a_validation_error() {
    let fx = WorkerFixture::new();
    rejected(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "enormous", "reason": "R"}),
        )
        .await,
    );

    let (proposal, _) = submitted(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "large", "reason": "R"}),
        )
        .await,
    );
    assert_eq!(proposal.kind, ProposalKind::EffortEscalation);
}

#[tokio::test]
async fn effort_escalation_same_level_is_refused_without_cancelling_or_raising_gatekeeper() {
    let fx = WorkerFixture::new_running();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    fx.server_state
        .work_db
        .update_work_item(
            &fx.work_item_id,
            boss_protocol::WorkItemPatch {
                effort_level: Some("large".to_owned()),
                effort_matched_rule: Some("worker escalation".to_owned()),
                effort_reasons: Some("prior escalation".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    fx.server_state
        .work_db
        .record_execution_launch_config(
            &fx.execution_id,
            "claude",
            "opus",
            Some(boss_protocol::EffortLevel::Large),
        )
        .unwrap();

    let err = rejected(
        submit(
            &fx,
            ProposalKind::EffortEscalation,
            json!({"requested_level": "large", "reason": "still complex"}),
        )
        .await,
    );
    assert_eq!(err.code, ProposalErrorCode::NotAccepted);
    assert!(
        err.message.contains("large"),
        "error must state current level `large`: {}",
        err.message
    );
    assert!(
        err.message.contains("continue the work"),
        "error must tell worker to continue the work: {}",
        err.message
    );

    let exec = fx.server_state.work_db.get_execution(&fx.execution_id).unwrap();
    assert_eq!(
        exec.status,
        ExecutionStatus::Running,
        "running execution must not be cancelled when escalation is refused",
    );
    let executions = fx.server_state.work_db.list_executions(Some(&fx.work_item_id)).unwrap();
    assert_eq!(
        executions.len(),
        1,
        "no new execution may be queued when escalation is refused; got {executions:?}",
    );
    assert!(
        fx.server_state
            .work_db
            .list_gatekeeper_events_for_item(&fx.work_item_id)
            .unwrap()
            .is_empty(),
        "refused escalation must not raise a gatekeeper event",
    );
}
