use super::*;
use boss_protocol::{ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewClassification};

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

fn auto_apply_flags() -> ProposalApplyFlags {
    ProposalApplyFlags {
        auto_apply_effort_escalation: true,
        ..ProposalApplyFlags::default()
    }
}

fn submit_effort(
    db: &WorkDb,
    execution_id: &str,
    work_item_id: &str,
    level: &str,
    reason: &str,
    key: &str,
    flags: ProposalApplyFlags,
) -> SubmitWorkerProposalOutcome {
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id,
            work_item_id,
            kind: ProposalKind::EffortEscalation,
            payload_json: &serde_json::json!({
                "requested_level": level,
                "reason": reason,
            })
            .to_string(),
            idempotency_key: key,
        },
        flags,
    )
    .unwrap()
    .unwrap()
}

fn set_effort(db: &WorkDb, work_item_id: &str, level: &str) {
    db.update_work_item(
        work_item_id,
        WorkItemPatch {
            effort_level: Some(level.to_owned()),
            effort_matched_rule: Some("rule 7 (short desc fallback)".to_owned()),
            effort_reasons: Some("initial estimate".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
}

fn assert_human_only_max(
    db: &WorkDb,
    outcome: &SubmitWorkerProposalOutcome,
    chore_id: &str,
    execution_id: &str,
    expected_level: boss_protocol::EffortLevel,
    reason: &str,
) {
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let decision = outcome
        .proposal
        .decision_reason
        .as_deref()
        .expect("worker must be told max is human-only");
    assert!(decision.contains("`max` can only be set by a human"), "got: {decision}");
    assert!(
        decision.contains("Continue the work at the current level"),
        "got: {decision}"
    );
    assert!(
        outcome
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(|r| r.starts_with("attn_")),
        "max request must not write an effort_escalations applied_ref; got {:?}",
        outcome.proposal.applied_ref,
    );
    assert!(
        outcome.effort_escalation_applied.is_none(),
        "max request must not report an applied effort change"
    );

    let WorkItem::Chore(task) = db.get_work_item(chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(expected_level));
    assert_eq!(
        task.effort_matched_rule.as_deref(),
        Some("rule 7 (short desc fallback)")
    );
    assert_eq!(task.effort_reasons.as_deref(), Some("initial estimate"));
    assert!(
        db.list_effort_escalations_for_product(&task.product_id, None)
            .unwrap()
            .is_empty(),
        "unapplied max must not write an effort_escalations promotion row"
    );

    let items = db.list_attention_items(execution_id).unwrap();
    let notice = items
        .iter()
        .find(|i| i.kind == boss_engine_storage_values::attention_kinds::EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND)
        .expect("max request must remain visible as a prominent notice");
    assert!(notice.title.contains("max"), "got: {}", notice.title);
    assert!(notice.body_markdown.contains(reason));
    assert!(notice.body_markdown.contains("not applied"));
    assert!(
        items
            .iter()
            .all(|i| i.kind != boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND),
        "human-only max must not pause the run with worker_escalation: {items:?}"
    );

    let exec = db.get_execution(execution_id).unwrap();
    assert_eq!(
        exec.status,
        ExecutionStatus::Running,
        "running execution must stay live when max is not applied"
    );
}

#[test]
fn auto_apply_effort_escalation_max_from_small_leaves_effort_and_run_unchanged() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Cross-subsystem recovery");
    set_effort(&db, &chore_id, "small");
    start_run(&db, &execution_id, "run-max-small");
    db.record_execution_launch_config(
        &execution_id,
        "claude",
        "sonnet",
        Some(boss_protocol::EffortLevel::Small),
    )
    .unwrap();
    let reason = "needs full planning-grade effort across engine and CLI";
    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        reason,
        "esc-max-from-small",
        auto_apply_flags(),
    );
    assert_human_only_max(
        &db,
        &outcome,
        &chore_id,
        &execution_id,
        boss_protocol::EffortLevel::Small,
        reason,
    );
    let proposals = db
        .list_worker_proposals_for_work_item(&chore_id, Some(ProposalKind::EffortEscalation), None)
        .unwrap();
    assert_eq!(proposals.len(), 1);
    assert!(proposals[0].payload_json.contains("\"requested_level\":\"max\""));
}

#[test]
fn auto_apply_effort_escalation_max_from_large_leaves_effort_and_run_unchanged() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Rebase with conflicts");
    set_effort(&db, &chore_id, "large");
    start_run(&db, &execution_id, "run-max-large");
    db.record_execution_launch_config(&execution_id, "claude", "opus", Some(boss_protocol::EffortLevel::Large))
        .unwrap();
    let reason = "same conflict still needs planning-grade effort";
    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        reason,
        "esc-max-from-large",
        auto_apply_flags(),
    );
    assert_human_only_max(
        &db,
        &outcome,
        &chore_id,
        &execution_id,
        boss_protocol::EffortLevel::Large,
        reason,
    );
}

#[test]
fn auto_apply_effort_escalation_max_cap_off_honours_level_and_surfaces_notice() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Frontier work");
    set_effort(&db, &chore_id, "small");
    let reason = "needs full planning-grade effort across engine and CLI";
    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        reason,
        "esc-max-cap-off",
        ProposalApplyFlags {
            auto_apply_effort_escalation: true,
            worker_effort_escalation_caps_at_large: false,
            ..ProposalApplyFlags::default()
        },
    );

    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Max));
    assert_eq!(task.effort_matched_rule.as_deref(), Some("worker escalation"));
    assert_eq!(task.effort_reasons.as_deref(), Some(reason));

    let applied = outcome
        .effort_escalation_applied
        .expect("kill-switch off must report applied escalation");
    let notice_id = applied
        .max_notice_id
        .expect("honoured max must file a prominent notice");
    let notice = db.get_attention_item(&notice_id).unwrap();
    assert_eq!(
        notice.kind,
        boss_engine_storage_values::attention_kinds::EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND
    );
    assert!(notice.title.contains("max"), "got: {}", notice.title);
    assert!(notice.body_markdown.contains(reason));
    assert!(
        outcome
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(|r| r.starts_with("esc_")),
        "honoured max must write an effort_escalations applied_ref; got {:?}",
        outcome.proposal.applied_ref,
    );
}

#[test]
fn human_can_still_set_max_after_worker_max_request() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Human override");
    set_effort(&db, &chore_id, "small");
    start_run(&db, &execution_id, "run-human-max");
    db.record_execution_launch_config(
        &execution_id,
        "claude",
        "sonnet",
        Some(boss_protocol::EffortLevel::Small),
    )
    .unwrap();
    submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        "worker asked for max",
        "esc-then-human-max",
        auto_apply_flags(),
    );

    let updated = db
        .update_work_item(
            &chore_id,
            WorkItemPatch {
                effort_level: Some("max".to_owned()),
                effort_matched_rule: Some(String::new()),
                effort_reasons: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
    let WorkItem::Chore(task) = updated else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Max));
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Running,
        "human setting max must not cancel the live run"
    );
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

fn review_classification() -> ReviewClassification {
    ReviewClassification::builder()
        .changed_files(vec!["src/lib.rs".to_owned()])
        .complexity_flags(vec![])
        .has_production_code(true)
        .metadata_missing(vec![])
        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
        .profile(boss_protocol::ReviewProfile::Light)
        .subsystem_buckets(vec!["src".to_owned()])
        .additions(4)
        .deletions(1)
        .build()
}

fn start_run(db: &WorkDb, execution_id: &str, stamp: &str) {
    db.start_execution_run(
        execution_id,
        stamp,
        "repo-1",
        &format!("lease-{stamp}"),
        &format!("ws-{stamp}"),
        &format!("/tmp/{stamp}"),
    )
    .unwrap();
}

fn unlinked_ready_pr_review(db: &WorkDb, work_item_id: &str, cancelled_id: &str, batch_id: &str) -> Vec<String> {
    let linked: std::collections::HashSet<_> = db
        .review_batch_members(batch_id)
        .unwrap()
        .into_iter()
        .filter_map(|m| m.execution_id)
        .collect();
    db.list_executions(Some(work_item_id))
        .unwrap()
        .into_iter()
        .filter(|e| {
            e.id != cancelled_id
                && e.kind == ExecutionKind::PrReview
                && !e.status.is_terminal()
                && !linked.contains(&e.id)
        })
        .map(|e| e.id)
        .collect()
}

fn assert_reviewer_recovery(db: &WorkDb, execution_id: &str, batch_id: &str) {
    assert!(
        db.list_dead_review_batch_member_candidates()
            .unwrap()
            .iter()
            .any(|candidate| candidate.execution_id == execution_id)
    );
    let RetryDeadReviewBatchMember::Retried(successor) = db.retry_dead_review_batch_member(execution_id).unwrap()
    else {
        panic!("cancelled reviewer must recover through its role retry");
    };
    assert_eq!(successor.status, ExecutionStatus::Ready);
    assert!(
        db.review_batch_members(batch_id)
            .unwrap()
            .iter()
            .any(|member| member.execution_id.as_deref() == Some(successor.id.as_str()) && member.attempt == 2)
    );
}

#[test]
fn release_effort_escalation_last_remaining_reviewer_does_not_mint_unlinked_successor() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id, "Review target");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (batch, _) = db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(chore.id.clone())
                .base_sha("base-sha")
                .classification(review_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            &[ReviewBatchMemberCreateInput::builder()
                .attempt(1)
                .provider_effort("medium")
                .requested_driver("claude")
                .resolved_model("test-model")
                .role(ReviewBatchMemberRole::ClaudeReviewer)
                .status(ReviewBatchMemberStatus::Pending)
                .execution_id(execution.id.clone())
                .build()],
        )
        .unwrap();
    start_run(&db, &execution.id, "review-1");

    let release = db
        .release_execution_for_effort_escalation(&execution.id, "reviewer escalation")
        .unwrap()
        .expect("live reviewer must be released");
    assert_eq!(release.cancelled_execution.status, ExecutionStatus::Cancelled);
    assert!(
        release.successor_execution.is_none(),
        "PrReview must not get a generic unlinked successor; got {:?}",
        release.successor_execution.as_ref().map(|e| &e.id),
    );
    assert!(
        unlinked_ready_pr_review(&db, &chore.id, &execution.id, &batch.id).is_empty(),
        "cancelled reviewer must not leave an unlinked ready PrReview execution",
    );
    let members = db.review_batch_members(&batch.id).unwrap();
    assert!(
        members
            .iter()
            .any(|m| m.execution_id.as_deref() == Some(execution.id.as_str())),
        "cancelled execution must remain the batch member so recovery can remint membership; got {members:?}",
    );
    assert_reviewer_recovery(&db, &execution.id, &batch.id);
}

#[test]
fn release_effort_escalation_reviewer_with_live_siblings_does_not_mint_unlinked_successor() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id, "Review target siblings");
    let executions: Vec<_> = (0..2)
        .map(|_| {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap()
        })
        .collect();
    let (batch, _) = db
        .create_review_batch(
            ReviewBatchCreateInput::builder()
                .cycle_root_id(chore.id.clone())
                .base_sha("base-sha")
                .classification(review_classification())
                .phase(ReviewBatchPhase::PreMerge)
                .pr_number(42)
                .pr_url("https://github.com/example/repo/pull/42")
                .target_sha("head-sha")
                .build(),
            &[
                ReviewBatchMemberCreateInput::builder()
                    .attempt(1)
                    .provider_effort("medium")
                    .requested_driver("claude")
                    .resolved_model("test-model")
                    .role(ReviewBatchMemberRole::ClaudeReviewer)
                    .status(ReviewBatchMemberStatus::Pending)
                    .execution_id(executions[0].id.clone())
                    .build(),
                ReviewBatchMemberCreateInput::builder()
                    .attempt(1)
                    .provider_effort("medium")
                    .requested_driver("codex")
                    .resolved_model("test-model")
                    .role(ReviewBatchMemberRole::CodexReviewer)
                    .status(ReviewBatchMemberStatus::Pending)
                    .execution_id(executions[1].id.clone())
                    .build(),
            ],
        )
        .unwrap();
    start_run(&db, &executions[0].id, "review-a");

    let release = db
        .release_execution_for_effort_escalation(&executions[0].id, "sibling reviewer")
        .unwrap()
        .expect("live reviewer must be released");
    assert!(release.successor_execution.is_none());
    assert!(unlinked_ready_pr_review(&db, &chore.id, &executions[0].id, &batch.id).is_empty());
    assert_eq!(
        db.get_execution(&executions[1].id).unwrap().status,
        ExecutionStatus::Ready,
        "live sibling must stay ready",
    );
    assert_reviewer_recovery(&db, &executions[0].id, &batch.id);
}

#[test]
fn release_effort_escalation_conflict_and_ci_do_not_mint_unlinked_successors() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id, "Remediation target");
    for (kind, stamp) in [
        (ExecutionKind::ConflictResolution, "conflict-1"),
        (ExecutionKind::CiRemediation, "ci-1"),
    ] {
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(kind.clone())
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        start_run(&db, &execution.id, stamp);
        let release = db
            .release_execution_for_effort_escalation(&execution.id, "side-table kind")
            .unwrap()
            .expect("live execution must be released");
        assert!(
            release.successor_execution.is_none(),
            "{kind:?} must not mint a generic successor; got {:?}",
            release.successor_execution.as_ref().map(|e| e.kind.clone()),
        );
        let extras: Vec<_> = db
            .list_executions(Some(&chore.id))
            .unwrap()
            .into_iter()
            .filter(|e| e.id != execution.id && e.kind == kind && !e.status.is_terminal())
            .collect();
        assert!(
            extras.is_empty(),
            "{kind:?} must not leave an unlinked ready successor; got {extras:?}",
        );
    }
}

#[test]
fn auto_apply_effort_escalation_non_implementation_kinds_file_attention_only() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id, "Remediation target");
    let effort_before = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(task) => task.effort_level,
        other => panic!("expected chore, got {other:?}"),
    };
    for (kind, stamp) in [
        (ExecutionKind::ConflictResolution, "conflict-esc"),
        (ExecutionKind::CiRemediation, "ci-esc"),
        (ExecutionKind::PrReview, "review-esc"),
    ] {
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(kind.clone())
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        start_run(&db, &execution.id, stamp);
        let payload_json = serde_json::json!({
            "requested_level": "large",
            "reason": "needs more headroom",
        })
        .to_string();
        let outcome = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution.id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &payload_json,
                    idempotency_key: stamp,
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: true,
                    ..ProposalApplyFlags::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(
            outcome.effort_escalation_applied.is_none(),
            "{kind:?} must not auto-apply an effort escalation"
        );
        let WorkItem::Chore(task) = db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(
            task.effort_level, effort_before,
            "{kind:?} must not rewrite task effort"
        );
        let items = db.list_attention_items(&execution.id).unwrap();
        assert!(
            items
                .iter()
                .any(|i| i.kind == boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND),
            "{kind:?} must fall back to a worker_escalation attention: {items:?}"
        );
        // The run is not cancelled by a request that was never applied.
        let still_live = db.list_executions(Some(&chore.id)).unwrap();
        assert!(
            still_live.iter().any(|e| e.id == execution.id && e.status.is_live()),
            "{kind:?} run must stay live"
        );
    }
    let escalations = db.list_effort_escalations_for_product(&chore.product_id, None).unwrap();
    assert!(escalations.is_empty(), "no effort_escalations audit rows expected");
}

#[test]
fn auto_apply_effort_escalation_max_from_non_implementation_kind_is_human_only_without_pause() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id, "Remediation target");
    set_effort(&db, &chore.id, "medium");
    for (kind, stamp) in [
        (ExecutionKind::ConflictResolution, "conflict-max"),
        (ExecutionKind::CiRemediation, "ci-max"),
        (ExecutionKind::PrReview, "review-max"),
    ] {
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(kind.clone())
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        start_run(&db, &execution.id, stamp);
        db.record_execution_launch_config(
            &execution.id,
            "claude",
            "sonnet",
            Some(boss_protocol::EffortLevel::Small),
        )
        .unwrap();
        let reason = "needs planning-grade effort";
        let outcome = submit_effort(&db, &execution.id, &chore.id, "max", reason, stamp, auto_apply_flags());
        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        let decision = outcome
            .proposal
            .decision_reason
            .as_deref()
            .expect("max request must return the human-only continuation reply");
        assert!(decision.contains("`max` can only be set by a human"), "got: {decision}");
        assert!(
            decision.contains("Continue the work at the current level"),
            "got: {decision}"
        );
        assert!(
            outcome.effort_escalation_applied.is_none(),
            "{kind:?} max request must not report an applied effort change"
        );

        let WorkItem::Chore(task) = db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(
            task.effort_level,
            Some(boss_protocol::EffortLevel::Medium),
            "{kind:?} max request must not rewrite task effort"
        );
        assert_eq!(
            task.effort_matched_rule.as_deref(),
            Some("rule 7 (short desc fallback)")
        );
        assert_eq!(task.effort_reasons.as_deref(), Some("initial estimate"));

        let items = db.list_attention_items(&execution.id).unwrap();
        let notice = items
            .iter()
            .find(|i| {
                i.kind == boss_engine_storage_values::attention_kinds::EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND
            })
            .unwrap_or_else(|| panic!("{kind:?} max request must leave a human-only notice: {items:?}"));
        assert!(notice.body_markdown.contains("stored effort remains: `medium`"));
        assert!(
            notice.body_markdown.contains("current run continues at `small`"),
            "{kind:?} notice must report the execution's own level: {}",
            notice.body_markdown
        );
        assert!(
            items
                .iter()
                .all(|i| { i.kind != boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND }),
            "{kind:?} max request must not pause the run with worker_escalation: {items:?}"
        );
        let still_live = db.list_executions(Some(&chore.id)).unwrap();
        assert!(
            still_live.iter().any(|e| e.id == execution.id && e.status.is_live()),
            "{kind:?} run must stay live"
        );
    }
    let escalations = db.list_effort_escalations_for_product(&chore.product_id, None).unwrap();
    assert!(escalations.is_empty(), "no effort_escalations audit rows expected");
}

#[test]
fn auto_apply_effort_escalation_max_on_product_design_records_notice_without_task() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(product.id.clone())
                .kind(ExecutionKind::ProductDesign)
                .repo_remote_url("https://github.com/test/repo")
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let outcome = submit_effort(
        &db,
        &execution.id,
        &product.id,
        "max",
        "design work needs planning-grade effort",
        "esc-product-design-max",
        auto_apply_flags(),
    );
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let decision = outcome
        .proposal
        .decision_reason
        .as_deref()
        .expect("max request must return the human-only continuation reply");
    assert!(decision.contains("`max` can only be set by a human"), "got: {decision}");
    assert!(
        outcome
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(|r| r.starts_with("attn_")),
        "non-task max request must leave a notice, not an effort_escalations row; applied_ref={:?}",
        outcome.proposal.applied_ref,
    );
    let items = db.list_attention_items(&execution.id).unwrap();
    assert!(
        items.iter().any(|i| {
            i.kind == boss_engine_storage_values::attention_kinds::EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND
        }),
        "non-task max request must leave a human-only notice: {items:?}"
    );
    assert!(
        items
            .iter()
            .all(|i| { i.kind != boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND }),
        "non-task max request must not pause the run with worker_escalation: {items:?}"
    );
    assert!(
        db.list_effort_escalations_for_product(&product.id, None)
            .unwrap()
            .is_empty(),
        "product design has no tasks.effort_level to update",
    );
}

#[test]
fn auto_apply_effort_escalation_max_notice_reports_run_level_not_stored_level() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Human raised effort");
    set_effort(&db, &chore_id, "max");
    start_run(&db, &execution_id, "run-max-notice-levels");
    db.record_execution_launch_config(
        &execution_id,
        "claude",
        "sonnet",
        Some(boss_protocol::EffortLevel::Small),
    )
    .unwrap();

    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        "needs planning-grade effort",
        "esc-max-notice-levels",
        auto_apply_flags(),
    );
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let items = db.list_attention_items(&execution_id).unwrap();
    let notice = items
        .iter()
        .find(|i| i.kind == boss_engine_storage_values::attention_kinds::EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND)
        .expect("max request must leave a human-only notice");
    assert!(
        notice.body_markdown.contains("stored effort remains: `max`"),
        "stored effort must remain the task level: {}",
        notice.body_markdown
    );
    assert!(
        notice.body_markdown.contains("current run continues at `small`"),
        "run level must be the execution's own level, not the task level: {}",
        notice.body_markdown
    );
}

#[test]
fn auto_apply_effort_escalation_large_does_not_lower_human_set_max() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Human override then escalation");
    set_effort(&db, &chore_id, "small");
    start_run(&db, &execution_id, "run-human-max-then-large");
    db.record_execution_launch_config(
        &execution_id,
        "claude",
        "sonnet",
        Some(boss_protocol::EffortLevel::Small),
    )
    .unwrap();
    submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        "worker asked for max",
        "esc-large-after-max-first",
        auto_apply_flags(),
    );
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            effort_level: Some("max".to_owned()),
            effort_matched_rule: Some("human override".to_owned()),
            effort_reasons: Some("owner approved max".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "large",
        "worker now asks for large",
        "esc-large-after-max-second",
        auto_apply_flags(),
    );
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let decision = outcome
        .proposal
        .decision_reason
        .as_deref()
        .expect("stored-effort guard must return a decision reason");
    assert!(decision.contains("re-dispatch at `max`"), "got: {decision}");
    assert!(
        outcome
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(crate::effort_escalation_ref_releases_run),
        "the run is below stored effort and must be released; got {:?}",
        outcome.proposal.applied_ref,
    );
    assert!(
        outcome.effort_escalation_applied.is_none(),
        "stored effort did not change"
    );
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Max));
    assert_eq!(task.effort_matched_rule.as_deref(), Some("human override"));
    assert_eq!(task.effort_reasons.as_deref(), Some("owner approved max"));
    assert!(
        db.list_effort_escalations_for_product(&task.product_id, None)
            .unwrap()
            .is_empty(),
        "refusing to lower stored effort must not write an effort_escalations row"
    );
}

#[test]
fn auto_apply_effort_escalation_cap_off_overwrites_higher_stored_effort() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Kill switch with raised effort");
    set_effort(&db, &chore_id, "max");
    start_run(&db, &execution_id, "run-cap-off-stored-max");
    db.record_execution_launch_config(
        &execution_id,
        "claude",
        "sonnet",
        Some(boss_protocol::EffortLevel::Small),
    )
    .unwrap();

    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "large",
        "needs large",
        "esc-cap-off-stored-max",
        ProposalApplyFlags {
            worker_effort_escalation_caps_at_large: false,
            ..auto_apply_flags()
        },
    );

    assert!(outcome.effort_escalation_applied.is_some());
    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(task.effort_level, Some(boss_protocol::EffortLevel::Large));
}

#[test]
fn auto_apply_effort_escalation_ingresses_gatekeeper_for_applied_levels() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Coordinator visibility");
    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "large",
        "needs more headroom",
        "esc-gatekeeper-large",
        ProposalApplyFlags {
            auto_apply_effort_escalation: true,
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    );
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let events = db.list_gatekeeper_events_for_item(&chore_id).unwrap();
    assert_eq!(
        events.len(),
        1,
        "auto-apply must still ingress EffortEscalation; got {events:?}"
    );
    assert_eq!(
        events[0].trigger_kind,
        boss_protocol::GatekeeperTriggerKind::EffortEscalation
    );
}

#[test]
fn auto_apply_effort_escalation_max_does_not_ingress_gatekeeper() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Coordinator visibility");
    set_effort(&db, &chore_id, "small");
    let outcome = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        "needs planning-grade effort",
        "esc-gatekeeper-max",
        ProposalApplyFlags {
            auto_apply_effort_escalation: true,
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    );
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    assert!(
        db.list_gatekeeper_events_for_item(&chore_id).unwrap().is_empty(),
        "unapplied max must not raise a gatekeeper event"
    );
}

#[test]
fn auto_apply_effort_escalation_on_product_design_files_attention() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(product.id.clone())
                .kind(ExecutionKind::ProductDesign)
                .repo_remote_url("https://github.com/test/repo")
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &product.id,
                kind: ProposalKind::EffortEscalation,
                payload_json: &serde_json::json!({
                    "requested_level": "large",
                    "reason": "design work is bigger than estimated",
                })
                .to_string(),
                idempotency_key: "esc-product-design",
            },
            ProposalApplyFlags {
                auto_apply_effort_escalation: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    assert!(
        outcome
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(|r| r.starts_with("attn_")),
        "non-task escalation must file attention, not an effort_escalations row; applied_ref={:?}",
        outcome.proposal.applied_ref,
    );
    let items = db.list_attention_items(&execution.id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| {
                i.kind == boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND
                    && i.status == "open"
            })
            .count(),
        1,
        "non-task auto-apply must surface a coordinator-visible worker_escalation; got {items:?}",
    );
    assert!(
        db.list_effort_escalations_for_product(&product.id, None)
            .unwrap()
            .is_empty(),
        "product design has no tasks.effort_level to update",
    );
}

/// Flag-off `effort_escalation` files a `worker_escalation`-kind
/// attention item (the prior behaviour). That row, while unresolved, is
/// the entire auto-nudge-pause mechanism
/// (`unresolved_worker_signal_reason` in completion re-derives it
/// reactively), so asserting the row exists open with the right kind is
/// asserting the pause takes effect.
#[test]
fn auto_apply_effort_escalation_files_a_worker_escalation_attention() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Cleanup");

    let outcome = submit(
        &db,
        &execution_id,
        &chore_id,
        ProposalKind::EffortEscalation,
        r#"{"requested_level":"large","reason":"multi-subsystem race"}"#,
        "key-1",
    )
    .unwrap();

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    assert_eq!(
        outcome.proposal.decided_by,
        Some(boss_protocol::ProposalDecider::Policy)
    );
    let applied_ref = outcome.proposal.applied_ref.unwrap();

    let items = db.list_attention_items(&execution_id).unwrap();
    let item = items.iter().find(|i| i.id == applied_ref).unwrap();
    assert_eq!(
        item.kind,
        boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND
    );
    assert_eq!(item.status, "open");
    assert!(item.body_markdown.contains("multi-subsystem race"));
    assert!(item.body_markdown.contains("large"));
}

#[test]
fn effort_escalation_refuses_level_not_strictly_above_execution_level() {
    let (_dir, db) = open_db();
    let (execution_id, chore_id) = execution_for_new_chore(&db, "Rebase with conflicts");
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            effort_level: Some("large".to_owned()),
            effort_matched_rule: Some("worker escalation".to_owned()),
            effort_reasons: Some("initial escalation".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_execution_launch_config(&execution_id, "claude", "opus", Some(boss_protocol::EffortLevel::Large))
        .unwrap();

    for requested in ["large", "medium", "small", "trivial"] {
        let payload_json = serde_json::json!({
            "requested_level": requested,
            "reason": "still needs effort",
        })
        .to_string();
        let err = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution_id,
                    work_item_id: &chore_id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &payload_json,
                    idempotency_key: &format!("esc-refuse-{requested}"),
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: true,
                    background_coordinator: true,
                    ..ProposalApplyFlags::default()
                },
            )
            .unwrap()
            .expect_err("escalation not strictly above current execution effort must be refused");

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
    }

    let WorkItem::Chore(task) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert!(
        db.list_effort_escalations_for_product(&task.product_id, None)
            .unwrap()
            .is_empty(),
        "refused escalation must not record an effort_escalations row",
    );
    assert!(
        db.list_gatekeeper_events_for_item(&chore_id).unwrap().is_empty(),
        "refused escalation must not raise a gatekeeper event",
    );
    assert!(
        db.list_worker_proposals_for_work_item(&chore_id, Some(ProposalKind::EffortEscalation), None)
            .unwrap()
            .is_empty(),
        "refused escalation must not persist a worker_proposals row",
    );

    // A request for `max` is recorded without changing effort.
    let accepted = submit_effort(
        &db,
        &execution_id,
        &chore_id,
        "max",
        "genuinely needs max",
        "esc-accept-max",
        ProposalApplyFlags {
            auto_apply_effort_escalation: true,
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    );
    assert_eq!(accepted.proposal.state, ProposalState::Applied);
    let WorkItem::Chore(after) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(after.effort_level, Some(boss_protocol::EffortLevel::Large));
    assert!(
        db.list_gatekeeper_events_for_item(&chore_id).unwrap().is_empty(),
        "unapplied max must not raise a gatekeeper event"
    );
}
