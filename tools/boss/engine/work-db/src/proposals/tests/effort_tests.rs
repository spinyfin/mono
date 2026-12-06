use super::*;

#[test]
fn auto_apply_effort_escalation_flag_on_updates_effort_provenance_and_audit() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Recover quotas across subsystems");
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            effort_level: Some("medium".to_owned()),
            effort_matched_rule: Some("rule 4 (multi-surface)".to_owned()),
            effort_reasons: Some("initial estimate".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let reason = "requires transactional allocation, probe scheduling, and CLI controls";
    let payload_json = serde_json::json!({
        "requested_level": "large",
        "reason": reason,
    })
    .to_string();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &chore_id,
                kind: ProposalKind::EffortEscalation,
                payload_json: &payload_json,
                idempotency_key: "esc-auto-1",
            },
            ProposalApplyFlags {
                auto_apply_effort_escalation: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    assert_eq!(
        outcome.proposal.decided_by,
        Some(boss_protocol::ProposalDecider::Policy)
    );
    let decision_reason = outcome
        .proposal
        .decision_reason
        .as_deref()
        .expect("auto-applied effort escalation must tell worker new level applies on next dispatch");
    assert!(decision_reason.contains("large"), "got: {decision_reason}");
    assert!(decision_reason.contains("next dispatch"), "got: {decision_reason}");

    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Large));
    assert_eq!(task.effort_matched_rule.as_deref(), Some("worker escalation"));
    assert_eq!(task.effort_reasons.as_deref(), Some(reason));

    // Audit row recorded in `effort_escalations`.
    let escalations = db.list_effort_escalations_for_product(&task.product_id, None).unwrap();
    assert_eq!(escalations.len(), 1);
    assert_eq!(escalations[0].work_item_id, chore_id);
    assert_eq!(escalations[0].original_level, boss_protocol::EffortLevel::Medium);
    assert_eq!(escalations[0].new_level, boss_protocol::EffortLevel::Large);
    assert_eq!(escalations[0].rule_id.as_deref(), Some("rule 4 (multi-surface)"));
    assert_eq!(
        outcome.proposal.applied_ref.as_deref(),
        Some(escalations[0].id.as_str())
    );

    // No open `worker_escalation` attention item to pause nudging / hold slot.
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        items
            .iter()
            .all(|i| i.kind != boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND),
        "auto-applied effort escalation must not file a slot-holding worker_escalation attention: {items:?}",
    );
    assert!(
        outcome
            .effort_escalation_applied
            .as_ref()
            .is_some_and(|a| a.max_notice_id.is_none()),
        "non-max escalation should not file a max notice",
    );
}

#[test]
fn auto_apply_effort_escalation_max_honours_level_and_surfaces_prominent_notice() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Cross-subsystem recovery");
    let reason = "needs full planning-grade effort across engine and CLI";
    let payload_json = serde_json::json!({
        "requested_level": "max",
        "reason": reason,
    })
    .to_string();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &chore_id,
                kind: ProposalKind::EffortEscalation,
                payload_json: &payload_json,
                idempotency_key: "esc-max-1",
            },
            ProposalApplyFlags {
                auto_apply_effort_escalation: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();

    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Max));
    assert_eq!(task.effort_matched_rule.as_deref(), Some("worker escalation"));
    assert_eq!(task.effort_reasons.as_deref(), Some(reason));

    let applied = outcome
        .effort_escalation_applied
        .expect("must report applied escalation");
    let notice_id = applied
        .max_notice_id
        .expect("max escalation must file a prominent notice");
    let notice = db.get_attention_item(&notice_id).unwrap();
    assert_eq!(
        notice.kind,
        boss_engine_storage_values::attention_kinds::EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND
    );
    assert!(notice.title.contains("max"), "got: {}", notice.title);
    assert!(notice.body_markdown.contains(reason));
}

#[test]
fn release_execution_for_effort_escalation_cancels_live_run_and_queues_successor() {
    let (_dir, db) = open_db();
    let (execution_id, _chore_id) = execution_for_new_chore(&db, "Escalated chore");
    db.start_execution_run(&execution_id, "run-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();

    let release = db
        .release_execution_for_effort_escalation(&execution_id, "escalated to large")
        .unwrap()
        .expect("live execution must be released");
    assert_eq!(release.cancelled_execution.status, ExecutionStatus::Cancelled);
    let cancel_source: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT cancel_source FROM work_executions WHERE id = ?1",
            [&execution_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        cancel_source.as_deref(),
        Some(boss_protocol::CancelSource::EffortEscalation.as_str()),
    );
    assert_eq!(release.released_lease_id.as_deref(), Some("lease-1"));
    assert_eq!(release.released_workspace_path.as_deref(), Some("/tmp/ws-1"));
    // Lease column stays intact for `finish_worker_teardown` to claim and
    // release after pane death + preservation; `preferred_workspace_id` is
    // already preserved on both the cancelled execution and its successor.
    assert_eq!(release.cancelled_execution.cube_lease_id.as_deref(), Some("lease-1"));
    assert_eq!(
        release.cancelled_execution.preferred_workspace_id.as_deref(),
        Some("ws-1")
    );

    let successor = release
        .successor_execution
        .expect("autostart chore must get a ready successor for next dispatch");
    assert_ne!(successor.id, execution_id);
    assert_eq!(successor.status, ExecutionStatus::Ready);
    assert_eq!(successor.preferred_workspace_id.as_deref(), Some("ws-1"));

    // Idempotent on repeat call.
    assert!(
        db.release_execution_for_effort_escalation(&execution_id, "repeat")
            .unwrap()
            .is_none()
    );
}
