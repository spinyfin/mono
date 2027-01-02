use super::*;

#[test]
fn merged_design_with_unapproved_revised_plan_raises_owner_card_and_keeps_done_status() {
    let (_dir, db, design, execution) = fixture();
    // Initial plan is approved.
    submit_with_bg(&db, &design, &execution, &plan("Initial"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Approve the initial plan."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve,
            findings: vec![],
            question: None,
        },
    )
    .unwrap();

    // A design revision replaces it with a revised plan, which re-enters
    // editorial review as pending.
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design).product_id)
                .project_id(task(&db, &design).project_id.unwrap())
                .name("Revise design plan")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active' WHERE id = ?1",
            params![revision.id, design],
        )
        .unwrap();
    let rev_exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    submit_with_bg(&db, &design, &rev_exec.id, &plan("Revised"), "plan-2");
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::Pending
    );

    // Owner merges the design PR after the revision's run is terminal.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id IN (?1, ?2)",
            params![execution, rev_exec.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();

    let observation = db
        .observe_chore_pr_merged_with_plan_gate(&design, "https://github.com/o/r/pull/7", true)
        .unwrap();
    assert!(observation.completed_task.is_some());
    assert_eq!(task(&db, &design).status, TaskStatus::Done);

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    let question_id = stored
        .review
        .escalation_question_id
        .clone()
        .expect("merge with an unapproved plan must raise an owner card");
    let questions = db.list_operator_questions(&design).unwrap();
    assert!(
        questions
            .iter()
            .any(|q| q.question.id == question_id && q.status == boss_protocol::OperatorQuestionStatus::Open)
    );
    assert!(
        db.get_active_gatekeeper_event_for_item(&design).unwrap().is_none(),
        "the in-flight coordinator review must be superseded by the owner card"
    );

    // Owner Yes with a terminal execution must keep the merged design
    // done and must not mint a fresh worker execution.
    let executions_before = db.list_executions(Some(&design)).unwrap().len();
    db.answer_operator_question_from(
        &question_id,
        boss_protocol::OperatorAnswer::YesNo { value: true },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    assert_eq!(task(&db, &design).status, TaskStatus::Done);
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::Approved
    );
    assert_eq!(
        db.list_executions(Some(&design)).unwrap().len(),
        executions_before,
        "owner approval must not re-dispatch a worker against the merged design"
    );
}

#[test]
fn escalation_yes_with_terminal_execution_restores_pr_state_instead_of_queueing() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Needs owner call"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Escalate to the owner."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Confirm the split.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve this plan?".into(),
                explanation: "Context:\nThe plan needs an owner call.\nYes:\nApprove it.\nNo:\nReturn it for revision.\nRecommendation:\nI recommend Yes.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let question_id = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    assert_eq!(task(&db, &design).status, TaskStatus::Blocked);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    let executions_before = db.list_executions(Some(&design)).unwrap().len();
    db.answer_operator_question_from(
        &question_id,
        boss_protocol::OperatorAnswer::YesNo { value: true },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();

    // The bound PR is still open, so the item returns to review rather
    // than being queued for a fresh worker.
    assert_eq!(task(&db, &design).status, TaskStatus::InReview);
    assert_eq!(
        db.list_executions(Some(&design)).unwrap().len(),
        executions_before,
        "owner approval must not mint a worker execution"
    );
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::Approved
    );
}

#[test]
fn timed_out_plan_reviews_back_off_and_stop_at_the_attempt_cap() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Times out"), "plan-1");
    let event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    let attempts: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT review_attempts FROM project_plan_proposals WHERE design_task_id = ?1",
            [&design],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attempts, 1, "submission-time enqueue counts as one attempt");

    db.promote_gatekeeper_event_passthrough(&event.id, boss_protocol::GatekeeperDisposition::PassthroughTimeout)
        .unwrap();
    assert!(
        db.enqueue_project_plan_reviews().unwrap().is_empty(),
        "a timed-out review must not be re-enqueued by the same sweep"
    );

    // Once the backoff elapses the sweep retries and records the attempt.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = '0' WHERE id = ?1",
            [&event.id],
        )
        .unwrap();
    assert_eq!(db.enqueue_project_plan_reviews().unwrap().len(), 1);
    let attempts: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT review_attempts FROM project_plan_proposals WHERE design_task_id = ?1",
            [&design],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attempts, 2);

    // At the cap the sweep stops retrying and raises the owner card.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET review_attempts = ?2 WHERE design_task_id = ?1",
            params![design, MAX_REVIEW_ATTEMPTS],
        )
        .unwrap();
    let active = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    db.promote_gatekeeper_event_passthrough(&active.id, boss_protocol::GatekeeperDisposition::PassthroughTimeout)
        .unwrap();
    assert!(db.enqueue_project_plan_reviews().unwrap().is_empty());
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(stored.review.escalation_question_id.is_some());
    assert!(
        db.get_active_gatekeeper_event_for_item(&design).unwrap().is_none(),
        "the capped plan must not keep enqueueing review events"
    );
}

#[test]
fn merge_completes_active_held_design_and_raises_plan_card_without_live_writer() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Held active"), "plan-1");
    // The design is held `active` for review but its writer is terminal, so
    // the merge poller owns the terminal transition.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&design])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();

    let observation = db
        .observe_chore_pr_merged_with_plan_gate(&design, "https://github.com/o/r/pull/7", true)
        .unwrap();
    assert!(observation.completed_task.is_some());
    assert_eq!(task(&db, &design).status, TaskStatus::Done);

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(
        stored.review.escalation_question_id.is_some(),
        "an active-held design merged with an unapproved plan must still get a route forward"
    );
}

#[test]
fn escalated_revision_plan_survives_design_merge_with_open_owner_card() {
    let (_dir, db, design, execution) = fixture();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design).product_id)
                .project_id(task(&db, &design).project_id.unwrap())
                .name("Revise design plan")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active' WHERE id = ?1",
            params![revision.id, design],
        )
        .unwrap();
    let rev_exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    submit_with_bg(&db, &design, &rev_exec.id, &plan("Escalated revision"), "rev-plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Revision plan needs owner call."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Confirm the split.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve revision plan?".into(),
                explanation: "Context:\nRevision bundled transport and CLI.\nYes:\nApprove.\nNo:\nReturn to revision worker.\nRecommendation:\nI recommend No.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let prior_question_id = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .expect("escalation must raise a card on the revision");
    assert_eq!(task(&db, &revision.id).status, TaskStatus::Blocked);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id IN (?1, ?2)",
            params![execution, rev_exec.id],
        )
        .unwrap();

    let observation = db
        .observe_chore_pr_merged_with_plan_gate(&design, "https://github.com/o/r/pull/7", true)
        .unwrap();
    assert!(observation.completed_task.is_some());
    assert_eq!(task(&db, &design).status, TaskStatus::Done);

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    let question_id = stored
        .review
        .escalation_question_id
        .clone()
        .expect("merge must re-raise an owner card after the revision card is withdrawn");
    assert_ne!(
        question_id, prior_question_id,
        "the withdrawn revision card must not be treated as still live"
    );
    let questions = db.list_operator_questions(&design).unwrap();
    assert!(
        questions
            .iter()
            .any(|q| q.question.id == question_id && q.status == boss_protocol::OperatorQuestionStatus::Open),
        "the recovered card must be open on the merged design"
    );

    db.answer_operator_question_from(
        &question_id,
        boss_protocol::OperatorAnswer::YesNo { value: true },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    assert_eq!(task(&db, &design).status, TaskStatus::Done);
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::Approved
    );
}

#[test]
fn enqueue_recovers_escalated_plan_after_owner_card_is_withdrawn() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Needs owner call"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Escalate to the owner."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Confirm the split.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve this plan?".into(),
                explanation: "Context:\nThe plan needs an owner call.\nYes:\nApprove it.\nNo:\nReturn it for revision.\nRecommendation:\nI recommend Yes.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let prior_question_id = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design])
        .unwrap();
    let withdrawn = db
        .list_operator_questions(&design)
        .unwrap()
        .into_iter()
        .find(|q| q.question.id == prior_question_id)
        .expect("the original card still exists");
    assert_eq!(withdrawn.status, boss_protocol::OperatorQuestionStatus::Withdrawn);
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::Escalated
    );

    db.enqueue_project_plan_reviews().unwrap();
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    let question_id = stored
        .review
        .escalation_question_id
        .clone()
        .expect("the catch-up sweep must re-raise an owner card");
    assert_ne!(question_id, prior_question_id);
    let questions = db.list_operator_questions(&design).unwrap();
    assert!(
        questions
            .iter()
            .any(|q| q.question.id == question_id && q.status == boss_protocol::OperatorQuestionStatus::Open)
    );
    assert_eq!(task(&db, &design).status, TaskStatus::Done);
}

#[test]
fn merged_design_plan_card_can_be_dismissed_without_touching_done_row() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Held active"), "plan-1");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.observe_chore_pr_merged_with_plan_gate(&design, "https://github.com/o/r/pull/7", true)
        .unwrap();
    assert_eq!(task(&db, &design).status, TaskStatus::Done);
    let question_id = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .expect("merge must raise an owner card");

    db.dismiss_operator_question_from(&design, Some(&question_id), Some("leave unapproved"), "human", None)
        .unwrap();

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert!(stored.review.escalation_question_id.is_none());
    let design_after = task(&db, &design);
    assert_eq!(design_after.status, TaskStatus::Done);
    assert!(design_after.blocked_reason.is_none());
    assert!(
        stored
            .review
            .summary
            .as_deref()
            .unwrap_or_default()
            .contains("leave unapproved")
    );
}

#[test]
fn background_coordinator_off_short_circuits_editorial_approval_for_every_status() {
    let (_dir, db, design, execution) = fixture();

    // 1. Pending with an active queued review event -> flag OFF returns false.
    submit_with_bg(&db, &design, &execution, &plan("Pending with event"), "plan-1");
    assert!(db.get_active_gatekeeper_event_for_item(&design).unwrap().is_some());
    let pending_plan = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert!(
        db.project_plan_requires_editorial_approval(&pending_plan, true)
            .unwrap()
    );
    assert!(
        !db.project_plan_requires_editorial_approval(&pending_plan, false)
            .unwrap(),
        "turning background_coordinator off must short-circuit Pending even with an active review event"
    );

    // 2. ChangesRequested -> flag OFF returns false and allows delivery.
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Needs split."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec!["Split the two subsystems.".into()],
            question: None,
        },
    )
    .unwrap();
    let changes_plan = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(changes_plan.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert!(
        db.project_plan_requires_editorial_approval(&changes_plan, true)
            .unwrap()
    );
    assert!(
        !db.project_plan_requires_editorial_approval(&changes_plan, false)
            .unwrap(),
        "turning background_coordinator off must short-circuit ChangesRequested"
    );
    assert!(
        db.unapproved_project_plan_blocker_for_execution(&execution, false)
            .unwrap()
            .is_none()
    );

    // 3. Escalated -> flag OFF returns false, allows delivery, and allows replacement submission.
    submit_with_bg(&db, &design, &execution, &plan("Will escalate"), "plan-2");
    let binding2 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding2,
        &review_outcome("Escalate to owner."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Confirm scope.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve escalated plan?".into(),
                explanation: "Context:\nNeeds call.\nYes:\nApprove.\nNo:\nRevise.\nRecommendation:\nI recommend Yes."
                    .into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let escalated_plan = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(escalated_plan.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(
        db.project_plan_requires_editorial_approval(&escalated_plan, true)
            .unwrap()
    );
    assert!(
        !db.project_plan_requires_editorial_approval(&escalated_plan, false)
            .unwrap(),
        "turning background_coordinator off must short-circuit Escalated"
    );
    assert!(
        db.unapproved_project_plan_blocker_for_execution(&execution, false)
            .unwrap()
            .is_none()
    );
    let replacement = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &design,
                kind: ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&ProjectPlanProposalPayload {
                    design_task_id: design.clone(),
                    submitted_execution_id: execution.clone(),
                    pr_url: Some("https://github.com/o/r/pull/7".into()),
                    pr_head_sha: Some("head-1".into()),
                    plan: plan("Flag-off replacement"),
                    continues: vec![],
                })
                .unwrap(),
                idempotency_key: "plan-flag-off-replace",
            },
            ProposalApplyFlags::default().with_background_coordinator(false),
        )
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(replacement.state, ProposalState::Applied);
}

#[test]
fn merged_design_with_open_worker_card_escalates_and_recovers_card_after_block_clears() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Pending at merge"), "plan-1");
    assert!(db.get_active_gatekeeper_event_for_item(&design).unwrap().is_some());

    // Mark the design task done first, then open an unrelated worker card on
    // the design task so `ensure_merged_design_plan_route_forward_in_tx` sees
    // an open worker card and cannot raise the plan card immediately.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design])
        .unwrap();
    let other_qid = next_id("oq");
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions
             (id, work_item_id, question_json, status, created_at, question_kind)
             VALUES (?1, ?2, ?3, 'open', '100', 'worker')",
            params![
                other_qid,
                design,
                serde_json::to_string(&OperatorQuestion {
                    text: "Unrelated question?".into(),
                    explanation: "Context:\nOther.\nYes:\nYes.\nNo:\nNo.\nRecommendation:\nYes.".into(),
                    answer_type: OperatorAnswerType::YesNo,
                })
                .unwrap()
            ],
        )
        .unwrap();

    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingEvents::new();
        ensure_merged_design_plan_route_forward_in_tx(&tx, &mut pending, &design, true, "200").unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(task(&db, &design).status, TaskStatus::Done);
    assert!(
        db.get_active_gatekeeper_event_for_item(&design).unwrap().is_none(),
        "in-flight coordinator review must be superseded even when another card is open"
    );
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(
        stored.review.escalation_question_id.is_none(),
        "card is queued until the blocking worker card closes"
    );

    // Close the unrelated card, then run the catch-up sweep -> merged-design card is raised.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'done' WHERE id = ?1",
            [&other_qid],
        )
        .unwrap();
    db.enqueue_project_plan_reviews().unwrap();
    let recovered = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(recovered.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(
        recovered.review.escalation_question_id.is_some(),
        "sweep must raise the merged-design card once the unrelated card closes"
    );
    assert_eq!(task(&db, &design).status, TaskStatus::Done);
}

#[test]
fn request_changes_on_done_design_escalates_and_dismissed_card_recovers_while_owner_no_sticks() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Done design review"), "plan-1");
    let binding = claim_review_event(&db, &design);

    // Mark the design task done before the coordinator resolves with RequestChanges.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design])
        .unwrap();

    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Found issues after merge."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec!["Split the two entries.".into()],
            question: None,
        },
    )
    .unwrap();
    let after_verdict = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(
        after_verdict.review.status,
        ProjectPlanReviewStatus::Escalated,
        "request_changes on a done design must escalate to an owner decision rather than stranding"
    );
    let qid = after_verdict
        .review
        .escalation_question_id
        .clone()
        .expect("done design must receive an owner decision card");
    assert_eq!(task(&db, &design).status, TaskStatus::Done);

    // Dismissing the card leaves changes_requested immediately, and the sweep recovers it.
    db.dismiss_operator_question_from(&design, Some(&qid), Some("dismiss for now"), "human", None)
        .unwrap();
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::ChangesRequested
    );
    db.enqueue_project_plan_reviews().unwrap();
    let recovered = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(
        recovered.review.status,
        ProjectPlanReviewStatus::Escalated,
        "sweep must recover a dismissed merged-design plan back to an owner decision"
    );
    let recovered_qid = recovered
        .review
        .escalation_question_id
        .clone()
        .expect("sweep must raise a fresh merged-design card");
    assert_ne!(recovered_qid, qid);

    // Explicitly answering No leaves it unapproved and the sweep must NOT re-raise a card.
    db.answer_operator_question_from(
        &recovered_qid,
        boss_protocol::OperatorAnswer::YesNo { value: false },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::ChangesRequested
    );
    db.enqueue_project_plan_reviews().unwrap();
    let after_no_sweep = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(
        after_no_sweep.review.status,
        ProjectPlanReviewStatus::ChangesRequested,
        "explicit owner No on a merged design must not be re-raised by the sweep"
    );
    assert!(after_no_sweep.review.escalation_question_id.is_none());
}

#[test]
fn requeue_for_findings_preserves_blocked_status_and_dependency_gate() {
    let (_dir, db, design, _execution) = fixture();

    // 1. Blocked on an open owner card (`awaiting_operator_answer`).
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = 'Waiting on owner' WHERE id = ?1",
            [&design],
        )
        .unwrap();
    let requeued = db
        .requeue_work_item_for_project_plan_findings(&design, "Needs split", &["Split A and B".into()])
        .unwrap();
    assert!(!requeued, "must not requeue a task blocked on an owner decision");
    let after_blocked = task(&db, &design);
    assert_eq!(after_blocked.status, TaskStatus::Blocked);
    assert_eq!(
        after_blocked.blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    assert!(
        after_blocked.description.contains("Split A and B"),
        "findings must still be appended to the task description"
    );

    // 2. Unblocked status (`in_review`) but gated by an unfinished prerequisite dependency.
    let prereq = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design).product_id)
                .project_id(task(&db, &design).project_id.unwrap())
                .name("Blocking prerequisite")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', blocked_reason = NULL, blocked_detail = NULL WHERE id = ?1",
            [&design],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at) VALUES (?1, ?2, 'blocks', '100')",
            params![design, prereq.id],
        )
        .unwrap();
    let requeued_dep = db
        .requeue_work_item_for_project_plan_findings(&design, "Another finding", &["Fix edge".into()])
        .unwrap();
    assert!(
        !requeued_dep,
        "must not requeue a task with an unmet prerequisite dependency"
    );
    let after_dep = task(&db, &design);
    assert_eq!(after_dep.status, TaskStatus::InReview);
    assert!(after_dep.description.contains("Fix edge"));
}

#[test]
fn escalate_and_stalled_verdicts_queue_behind_open_worker_card_instead_of_looping() {
    let (_dir, db, design, execution) = fixture();

    // Part A: escalate verdict while another worker card is open.
    submit_with_bg(&db, &design, &execution, &plan("Escalate with open card"), "plan-1");
    let binding = claim_review_event(&db, &design);
    let blocker_qid = next_id("oq");
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions
             (id, work_item_id, question_json, status, created_at, question_kind)
             VALUES (?1, ?2, ?3, 'open', '100', 'worker')",
            params![
                blocker_qid,
                design,
                serde_json::to_string(&OperatorQuestion {
                    text: "Existing worker card?".into(),
                    explanation: "Context:\nOpen.\nYes:\nYes.\nNo:\nNo.\nRecommendation:\nYes.".into(),
                    answer_type: OperatorAnswerType::YesNo,
                })
                .unwrap()
            ],
        )
        .unwrap();

    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Escalate behind existing card."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Confirm split.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve plan?".into(),
                explanation: "Context:\nNeeds call.\nYes:\nApprove.\nNo:\nRevise.\nRecommendation:\nYes.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(stored.review.escalation_question_id.is_none());
    assert!(
        db.enqueue_project_plan_reviews().unwrap().is_empty(),
        "must not enqueue more coordinator review turns while escalated behind an open card"
    );

    // Close the blocking card -> sweep raises the queued escalation card.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'done' WHERE id = ?1",
            [&blocker_qid],
        )
        .unwrap();
    db.enqueue_project_plan_reviews().unwrap();
    let recovered = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(recovered.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(recovered.review.escalation_question_id.is_some());

    // Part B: stalled review cap on a done design with an open worker card transitions to escalated
    // and uses closed-design No wording when the card is raised.
    let (_dir2, db2, design2, exec2) = fixture();
    submit_with_bg(&db2, &design2, &exec2, &plan("Stalled on done"), "plan-stalled");
    let ev2 = db2.get_active_gatekeeper_event_for_item(&design2).unwrap().unwrap();
    db2.promote_gatekeeper_event_passthrough(&ev2.id, boss_protocol::GatekeeperDisposition::PassthroughTimeout)
        .unwrap();
    db2.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET review_attempts = ?2 WHERE design_task_id = ?1",
            params![design2, MAX_REVIEW_ATTEMPTS],
        )
        .unwrap();
    db2.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design2])
        .unwrap();
    let blocker_qid2 = next_id("oq");
    db2.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions
             (id, work_item_id, question_json, status, created_at, question_kind)
             VALUES (?1, ?2, ?3, 'open', '100', 'worker')",
            params![
                blocker_qid2,
                design2,
                serde_json::to_string(&OperatorQuestion {
                    text: "Existing card on done design?".into(),
                    explanation: "Context:\nOpen.\nYes:\nYes.\nNo:\nNo.\nRecommendation:\nYes.".into(),
                    answer_type: OperatorAnswerType::YesNo,
                })
                .unwrap()
            ],
        )
        .unwrap();
    assert!(db2.enqueue_project_plan_reviews().unwrap().is_empty());
    let stalled = db2.project_plan_for_design_task(&design2).unwrap().unwrap();
    assert_eq!(
        stalled.review.status,
        ProjectPlanReviewStatus::Escalated,
        "stalled review must transition out of pending even when another card is open"
    );
    assert!(stalled.review.escalation_question_id.is_none());

    // Also verify build_stalled_review_question wording for closed designs.
    let closed_q = build_stalled_review_question("Auth design", MAX_REVIEW_ATTEMPTS, true);
    assert!(
        closed_q.explanation.contains("Leave the merged design complete"),
        "closed-design stalled card must not promise worker re-dispatch: {}",
        closed_q.explanation
    );
    assert!(!closed_q.explanation.contains("re-dispatched"));
}

#[test]
fn unchanged_resubmission_on_same_head_after_round_three_approval_does_not_open_new_round() {
    let (_dir, db, design, execution) = fixture();

    // Round 1/3 -> RequestChanges; worker_proposals.decision_reason updates immediately.
    let p1 = submit_with_bg(&db, &design, &execution, &plan("Draft 1"), "plan-r1");
    let b1 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &b1,
        &review_outcome("Split storage from transport."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec!["Separate transport crate from storage crate.".into()],
            question: None,
        },
    )
    .unwrap();
    let p1_row = db.find_worker_proposal(&p1.id).unwrap().unwrap();
    let p1_reason = p1_row.decision_reason.unwrap_or_default();
    assert!(
        p1_reason.contains("editorial review requested changes (round 1/3)")
            && p1_reason.contains("Separate transport crate from storage crate."),
        "expected resolved findings on worker_proposals row, got: {p1_reason}"
    );

    // Round 2/3 -> RequestChanges.
    submit_with_bg(&db, &design, &execution, &plan("Draft 2"), "plan-r2");
    let b2 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &b2,
        &review_outcome("Adjust line estimate."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec!["Lower estimated_changed_lines on the transport slice.".into()],
            question: None,
        },
    )
    .unwrap();

    // Round 3/3 -> Approve.
    let approved_plan = plan("Final capability split");
    let p3 = submit_with_bg(&db, &design, &execution, &approved_plan, "plan-r3");
    let b3 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &b3,
        &review_outcome("Plan is cleanly decomposed."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve,
            findings: vec![],
            question: None,
        },
    )
    .unwrap();

    let p3_row = db.find_worker_proposal(&p3.id).unwrap().unwrap();
    let p3_reason = p3_row.decision_reason.unwrap_or_default();
    assert!(
        p3_reason.contains("editorial review approved (round 3/3)")
            && p3_reason.contains("you may proceed with declaring delivery"),
        "expected resolved approval on worker_proposals row, got: {p3_reason}"
    );

    let events_before = db
        .gatekeeper_digest_filtered(None, Some(&design), 20)
        .unwrap()
        .events
        .len();
    assert_eq!(events_before, 3);

    // Unchanged resubmission on the same PR head (`head-1`) must NOT open a new
    // gatekeeper review event or reset review_round / review_status.
    let resub = submit_with_bg(&db, &design, &execution, &approved_plan, "plan-r3-dup");
    assert_eq!(resub.state, ProposalState::Applied);
    let resub_reason = resub.decision_reason.unwrap_or_default();
    assert!(
        resub_reason.contains("unchanged from approved plan on current PR head")
            && resub_reason.contains("editorial review approved (round 3/3)"),
        "unexpected decision_reason on unchanged resubmission: {resub_reason}"
    );
    assert!(
        db.get_active_gatekeeper_event_for_item(&design).unwrap().is_none(),
        "unchanged resubmission on same PR head after approval must not enqueue a new review event"
    );
    let events_after = db
        .gatekeeper_digest_filtered(None, Some(&design), 20)
        .unwrap()
        .events
        .len();
    assert_eq!(events_after, events_before);

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(stored.review.round, 3);
    assert_eq!(stored.review.history.len(), 3);
    assert!(
        db.unapproved_project_plan_blocker_for_execution(&execution, true)
            .unwrap()
            .is_none(),
        "approved unchanged plan must allow immediate delivery declaration"
    );
}

#[test]
fn changed_plan_after_approval_preserves_review_round_cap() {
    let (_dir, db, design, execution) = fixture();
    db.set_project_plan_convergence_review(false).unwrap();

    for round in 1..DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            &db,
            &design,
            &execution,
            &plan(&format!("Draft {round}")),
            &format!("cap-r{round}"),
        );
        let binding = claim_review_event(&db, &design);
        db.resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Revise."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec![format!("Fix round {round}")],
                question: None,
            },
        )
        .unwrap();
    }
    submit_with_bg(&db, &design, &execution, &plan("Approved at round 3"), "cap-r3");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Approved round 3."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve,
            findings: vec![],
            question: None,
        },
    )
    .unwrap();
    let approved = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(approved.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(approved.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);

    submit_with_bg(&db, &design, &execution, &plan("Changed entry"), "cap-changed");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(pending.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
    assert!(db.get_active_gatekeeper_event_for_item(&design).unwrap().is_some());
}

#[test]
fn design_revision_worker_proposals_list_surfaces_parent_design_plan_verdict() {
    let (_dir, db, design, execution) = fixture();
    let plan_proposal = submit_with_bg(&db, &design, &execution, &plan("Parent design plan"), "parent-p1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Approved parent plan."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve,
            findings: vec![],
            question: None,
        },
    )
    .unwrap();

    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design).product_id)
                .project_id(task(&db, &design).project_id.unwrap())
                .name("Design revision")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active' WHERE id = ?1",
            params![revision.id, design],
        )
        .unwrap();

    let visible = db
        .list_worker_proposals_for_work_item(&revision.id, None, None)
        .unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, plan_proposal.id);
    assert!(
        visible[0]
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("editorial review approved (round 1/3)"),
        "revision worker must see parent design plan's live review status: {:?}",
        visible[0].decision_reason
    );
}

fn large_plan_with_entries(count: usize, files_each: usize, extra_first: usize) -> ProjectPlan {
    let entries = (0..count)
        .map(|idx| ProjectPlanEntry {
            target_repo_remote_url: None,
            handle: Some(format!("unit-{}", idx + 1)),
            id: None,
            title: format!("Capability slice {}", idx + 1),
            kind: TaskKind::ProjectTask,
            deliverables: vec![format!("Deliver slice {}", idx + 1)],
            likely_changed_files: vec![format!("src/slice_{}.rs", idx + 1)],
            estimated_changed_files: files_each + if idx == 0 { extra_first } else { 0 },
            estimated_changed_lines: 240,
            generated_deletions: None,
            effort: EffortLevel::Medium,
            reasoning: "Independent capability boundary.".to_owned(),
            description: format!("Implement slice {}.", idx + 1),
            ordinal: Some((idx + 1) as i64),
            deferred: false,
            human_step: None,
        })
        .collect();
    ProjectPlan {
        entries,
        edges: vec![],
        merge_order_hints: vec![],
        confidence: Default::default(),
        notes: "Thirteen reviewable capability slices.".to_owned(),
    }
}

#[test]
fn merge_signoff_advances_large_plan_with_scope_decisions_to_review_and_approves_on_matching_head_merge() {
    use boss_protocol::DesignPlanMergeSignoffState;

    let (_dir, db, design, execution) = fixture();
    let reviewed_head = "0720827462db0bccbcd08e85eda443fce60f5921";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/5366', pr_head_sha = ?2 WHERE id = ?1",
            params![design, reviewed_head],
        )
        .unwrap();

    // Rounds 1 and 2 carry corrective findings; round 3 passes corrective review
    // with 13 rows (~190 estimated files) and scope decisions S1-S4.
    for round in 1..=2 {
        let payload = ProjectPlanProposalPayload {
            design_task_id: design.clone(),
            submitted_execution_id: execution.clone(),
            pr_url: Some("https://github.com/spinyfin/mono/pull/5366".to_owned()),
            pr_head_sha: Some(reviewed_head.to_owned()),
            plan: large_plan_with_entries(13, 14, 8 + round),
            continues: vec![],
        };
        let _ = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution,
                    work_item_id: &design,
                    kind: ProposalKind::ProjectPlan,
                    payload_json: &serde_json::to_string(&payload).unwrap(),
                    idempotency_key: &format!("r-{round}"),
                },
                ProposalApplyFlags::default().with_background_coordinator(true),
            )
            .unwrap();
        let binding = claim_review_event(&db, &design);
        db.resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Corrective findings."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec![format!("Round {round} corrective finding.")],
                question: None,
            },
        )
        .unwrap();
    }

    // Round 3: 13 tasks, 12*14 + 22 = 190 estimated files.
    let round3_plan = large_plan_with_entries(13, 14, 8);
    let total_files: usize = round3_plan.entries.iter().map(|e| e.estimated_changed_files).sum();
    assert_eq!(total_files, 190);
    let payload_r3 = ProjectPlanProposalPayload {
        design_task_id: design.clone(),
        submitted_execution_id: execution.clone(),
        pr_url: Some("https://github.com/spinyfin/mono/pull/5366".to_owned()),
        pr_head_sha: Some(reviewed_head.to_owned()),
        plan: round3_plan,
        continues: vec![],
    };
    let proposal_r3 = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &design,
                kind: ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&payload_r3).unwrap(),
                idempotency_key: "r-3",
            },
            ProposalApplyFlags::default().with_background_coordinator(true),
        )
        .unwrap()
        .unwrap()
        .proposal;

    let scope_decisions = vec![
        "Decision S1: Keep v1 configuration in the existing product settings store.".to_owned(),
        "Decision S2: Reuse the incremental board patch topic instead of adding a new stream.".to_owned(),
        "Decision S3: Gate automatic rollouts behind a default-on runtime feature flag.".to_owned(),
        "Decision S4: Defer cross-repository analytics until single-repo telemetry ships.".to_owned(),
    ];
    let binding_r3 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding_r3,
        &review_outcome("Corrective review passed in round 3; defer size and scope signoff to Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: Some("All 13 slices map cleanly to independent crate and UI boundaries.".to_owned()),
            scope_decisions: scope_decisions.clone(),
        },
    )
    .unwrap();

    // Design is NOT blocked before Review: no OperatorQuestion exists, worker
    // delivery is unblocked, and the task projects disclosures for Review.
    assert!(db.list_operator_questions(&design).unwrap().is_empty());
    assert_eq!(
        db.unapproved_project_plan_blocker_for_execution(&execution, true)
            .unwrap(),
        None,
        "AwaitingMergeApproval must let the design worker deliver cleanly to Review"
    );

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert!(
        db.project_plan_requires_editorial_approval(&stored, true).unwrap(),
        "Populator must remain gated until a matching human Merge completes"
    );
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::AwaitingMergeApproval);
    assert_eq!(stored.review.round, 3);
    let disclosures = stored.review.merge_disclosures.as_ref().expect("stored disclosures");
    assert_eq!(disclosures.in_scope_entry_count, 13);
    assert_eq!(disclosures.estimated_changed_files, 190);
    assert_eq!(disclosures.scope_decisions, scope_decisions);
    assert!(stored.review.merge_approval.is_none());

    // Move design to InReview as PR completion does.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();

    let projected = task(&db, &design)
        .design_plan_signoff
        .expect("Task projection must carry design_plan_signoff");
    assert_eq!(projected.state, DesignPlanMergeSignoffState::PendingMerge);
    assert_eq!(projected.in_scope_entry_count, 13);
    assert_eq!(projected.estimated_changed_files, 190);
    assert_eq!(projected.scope_decisions, scope_decisions);
    assert!(!projected.blocks_merge);
    assert!(projected.approval_statement.contains("0720827"));

    // Deliberate human Merge authorizes the exact reviewed head and proposal.
    let (pinned_prop, pinned_head) = match db
        .preflight_design_plan_merge_signoff(&design, "https://github.com/spinyfin/mono/pull/5366", true, true)
        .unwrap()
    {
        DesignPlanMergePreflight::RequiresPinnedApproval {
            proposal_id,
            reviewed_head_sha,
        } => (proposal_id, reviewed_head_sha),
        other => panic!("expected RequiresPinnedApproval, got {other:?}"),
    };
    assert_eq!(pinned_prop, proposal_r3.id);
    assert_eq!(pinned_head, reviewed_head);
    assert!(
        db.record_design_plan_merge_approval(
            &design,
            &pinned_prop,
            "https://github.com/spinyfin/mono/pull/5366",
            reviewed_head,
            "review_merge",
        )
        .unwrap()
    );
    db.record_merge_intent(
        &design,
        "https://github.com/spinyfin/mono/pull/5366",
        Some(reviewed_head),
    )
    .unwrap();

    let queued_proj = task(&db, &design).design_plan_signoff.unwrap();
    assert_eq!(queued_proj.state, DesignPlanMergeSignoffState::MergeRequested);
    let stored_queued = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert!(
        db.project_plan_requires_editorial_approval(&stored_queued, true)
            .unwrap(),
        "recording Merge intent must not pre-approve task creation before the PR merges"
    );

    // Merged PR at the exact reviewed head finalizes plan approval atomically.
    let obs = db
        .observe_chore_pr_merged_with_plan_gate_at_head(
            &design,
            "https://github.com/spinyfin/mono/pull/5366",
            Some(reviewed_head),
            true,
        )
        .unwrap();
    assert!(obs.completed_task.is_some());
    assert!(db.list_operator_questions(&design).unwrap().is_empty());
    let finalized = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert!(!db.project_plan_requires_editorial_approval(&finalized, true).unwrap());
    assert_eq!(finalized.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(
        finalized.review.merge_approval.as_ref().unwrap().approved_proposal_id,
        proposal_r3.id
    );
    assert_eq!(
        task(&db, &design).design_plan_signoff.unwrap().state,
        DesignPlanMergeSignoffState::Approved
    );
}

#[test]
fn merge_signoff_validation_distinguishes_clean_disclosures_from_defects_closed_designs_and_worker_questions() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Validated"), "v-1");
    let binding = claim_review_event(&db, &design);

    // ProjectPlanReview with MergeSignoff verdict is rejected (cannot smuggle findings/questions).
    let wrong_variant = db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Wrong variant."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::MergeSignoff,
            findings: vec!["Hidden defect.".into()],
            question: None,
        },
    );
    assert!(wrong_variant.is_err());

    // Empty disclosures (neither size_signoff nor scope_decisions) are rejected.
    let empty_disc = db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Empty signoff."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec![],
        },
    );
    assert!(empty_disc.is_err());

    // Blank scope decision entry is rejected.
    let blank_scope = db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Blank scope."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec!["   ".into()],
        },
    );
    assert!(blank_scope.is_err());

    // Missing PR head SHA (neither plan row nor task row has one) refuses merge-signoff
    // so signoff can never bind to an unknown commit, and a moved task head refuses too.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = NULL WHERE id = ?1", [&design])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET pr_head_sha = NULL WHERE design_task_id = ?1",
            [&design],
        )
        .unwrap();
    let missing_head = db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("No head sha."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec![],
        },
    );
    assert!(missing_head.is_err());

    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET pr_head_sha = 'head-1' WHERE design_task_id = ?1",
            [&design],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&design])
        .unwrap();
    let moved_head = db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Moved head sha."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec![],
        },
    );
    assert!(moved_head.is_err());

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-1' WHERE id = ?1", [&design])
        .unwrap();

    // An existing open worker question stays open and keeps the task Blocked when MergeSignoff resolves.
    let worker_q_id = {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
            [&design],
        )
        .unwrap();
        insert_open_yes_no_question(
            &conn,
            &design,
            &OperatorQuestion {
                text: "Use us-west for the v1 staging rollout?".into(),
                explanation: "Context:\nTwo staging endpoints exist.\nYes:\nTarget us-west.\nNo:\nTarget eu-central.\nRecommendation:\nI recommend Yes.".into(),
                answer_type: OperatorAnswerType::YesNo,
            },
            "1700000000",
            &binding.event_id,
            QUESTION_KIND_WORKER,
        )
        .unwrap()
    };

    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Plan itself only needs size signoff at Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec![],
        },
    )
    .unwrap();
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::AwaitingMergeApproval
    );
    let open_questions = db.list_operator_questions(&design).unwrap();
    assert_eq!(open_questions.len(), 1);
    assert_eq!(open_questions[0].question.id, worker_q_id);
    assert_eq!(open_questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(task(&db, &design).status, TaskStatus::Blocked);

    // Closed (`done`) design receiving ProjectPlanMergeSignoff escalates with DisclosuresCard
    // rather than stranding in AwaitingMergeApproval with no Merge action left.
    let (_dir2, db2, design2, exec2) = fixture();
    submit_with_bg(&db2, &design2, &exec2, &plan("Already merged"), "closed-1");
    let b2 = claim_review_event(&db2, &design2);
    db2.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&exec2],
        )
        .unwrap();
    db2.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&design2])
        .unwrap();
    db2.resolve_structured_gatekeeper_event(
        &b2,
        &review_outcome("Late merge-signoff after external merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep v1 local.".into()],
        },
    )
    .unwrap();
    let stored2 = db2.project_plan_for_design_task(&design2).unwrap().unwrap();
    assert_eq!(stored2.review.status, ProjectPlanReviewStatus::Escalated);
    let qid2 = stored2
        .review
        .escalation_question_id
        .expect("closed design must raise owner card");
    let q2 = db2
        .list_operator_questions(&design2)
        .unwrap()
        .into_iter()
        .find(|q| q.question.id == qid2)
        .unwrap();
    assert!(q2.question.explanation.contains("Decision S1: Keep v1 local."));
    assert_eq!(task(&db2, &design2).status, TaskStatus::Done);
}

#[test]
fn stale_merge_approval_invalidates_on_head_or_intent_changes_and_unsigned_external_merge_raises_owner_card() {
    use boss_protocol::DesignPlanMergeSignoffState;

    let (_dir, db, design, execution) = fixture();
    let prop1 = submit_with_bg(&db, &design, &execution, &plan("Initial slice"), "st-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Scope signoff at Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec!["Decision S1: Local SQLite cache only.".into()],
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();

    // Record human Merge approval and an active merge intent on head-1.
    let pr_url = "https://github.com/o/r/pull/7";
    assert!(
        db.record_design_plan_merge_approval(&design, &prop1.id, pr_url, "head-1", "review_merge")
            .unwrap()
    );
    let intent = db.record_merge_intent(&design, pr_url, Some("head-1")).unwrap();
    assert!(
        db.design_plan_merge_signoff_allows_continuation(&design, pr_url, Some("head-1"), true)
            .unwrap()
    );

    // Ending the merge intent (e.g. queue rejection or failed merge) clears merge_approval_json via trigger.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET status = 'needs_review' WHERE id = ?1",
            [&intent.id],
        )
        .unwrap();
    assert!(
        db.project_plan_for_design_task(&design)
            .unwrap()
            .unwrap()
            .review
            .merge_approval
            .is_none(),
        "ending merge_intents out of active must clear merge_approval_json"
    );
    assert!(
        !db.design_plan_merge_signoff_allows_continuation(&design, pr_url, Some("head-1"), true)
            .unwrap()
    );

    // Re-record human Merge approval, then cancel a Trunk intent: the
    // trunk_merge_intents trigger must clear merge_approval_json.
    assert!(
        db.record_design_plan_merge_approval(&design, &prop1.id, pr_url, "head-1", "review_merge")
            .unwrap()
    );
    let trunk = db
        .insert_trunk_merge_intent(
            crate::TrunkMergeIntentInsertInput::builder()
                .work_item_id(&design)
                .pr_url(pr_url)
                .pr_number(7)
                .repo("o/r")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .expect("first trunk insert is not a duplicate");
    assert!(db.retire_trunk_merge_intent(&trunk.id, "cancelled").unwrap());
    assert!(
        db.project_plan_for_design_task(&design)
            .unwrap()
            .unwrap()
            .review
            .merge_approval
            .is_none(),
        "retiring trunk_merge_intents as cancelled must clear merge_approval_json"
    );

    // Re-record human Merge approval on head-1, then advance PR head to head-2:
    // SQLite trigger clears merge_approval_json, Task projection becomes StaleHead,
    // Merge preflight refuses, and enqueue_project_plan_reviews re-opens coordinator review.
    assert!(
        db.record_design_plan_merge_approval(&design, &prop1.id, pr_url, "head-1", "review_merge")
            .unwrap()
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&design])
        .unwrap();
    assert!(
        db.project_plan_for_design_task(&design)
            .unwrap()
            .unwrap()
            .review
            .merge_approval
            .is_none(),
        "advancing tasks.pr_head_sha must invalidate recorded merge_approval_json"
    );
    let stale_proj = task(&db, &design).design_plan_signoff.unwrap();
    assert_eq!(stale_proj.state, DesignPlanMergeSignoffState::StaleHead);
    assert!(stale_proj.blocks_merge);
    assert!(
        matches!(
            db.preflight_design_plan_merge_signoff(&design, pr_url, true, true)
                .unwrap(),
            DesignPlanMergePreflight::Refused(_)
        ),
        "Merge preflight must refuse a stale PR head"
    );
    assert!(
        !db.design_plan_merge_signoff_allows_continuation(&design, pr_url, Some("head-2"), true)
            .unwrap()
    );

    let re_enqueued = db.enqueue_project_plan_reviews().unwrap();
    assert_eq!(
        re_enqueued.len(),
        1,
        "stale-head sweep must re-open plan review on head-2"
    );
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::Pending
    );
    assert!(
        db.design_plan_merge_signoff_allows_continuation(&design, pr_url, Some("head-2"), false)
            .unwrap(),
        "background_coordinator off must allow continuation for a Pending plan"
    );
    assert!(
        !db.design_plan_merge_signoff_allows_continuation(&design, pr_url, Some("head-2"), true)
            .unwrap(),
        "background_coordinator on must block continuation for a Pending plan that needs review"
    );

    // Unsigned external merge recovery (including head mismatch against an approved older head):
    let (_dir2, db2, design2, exec2) = fixture();
    let prop2 = submit_with_bg(&db2, &design2, &exec2, &plan("External merge slice"), "ext-1");
    let b2 = claim_review_event(&db2, &design2);
    db2.resolve_structured_gatekeeper_event(
        &b2,
        &review_outcome("Defer scope signoff to Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep CLI flag experimental.".into()],
        },
    )
    .unwrap();
    db2.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&exec2],
        )
        .unwrap();
    db2.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design2])
        .unwrap();
    // Human approved head-1, but someone pushed and merged head-2 directly on GitHub!
    assert!(
        db2.record_design_plan_merge_approval(&design2, &prop2.id, pr_url, "head-1", "review_merge")
            .unwrap()
    );
    db2.observe_chore_pr_merged_with_plan_gate_at_head(&design2, pr_url, Some("head-2"), true)
        .unwrap();

    assert_eq!(task(&db2, &design2).status, TaskStatus::Done);
    let post_merge = db2.project_plan_for_design_task(&design2).unwrap().unwrap();
    assert!(
        db2.project_plan_requires_editorial_approval(&post_merge, true).unwrap(),
        "mismatched merged head must NOT be retroactively approved"
    );
    assert_eq!(post_merge.review.status, ProjectPlanReviewStatus::Escalated);
    let qid = post_merge
        .review
        .escalation_question_id
        .expect("unsigned/mismatched external merge must raise owner disclosure card");
    let card = db2
        .list_operator_questions(&design2)
        .unwrap()
        .into_iter()
        .find(|q| q.question.id == qid)
        .unwrap();
    assert!(
        card.question
            .explanation
            .contains("Decision S1: Keep CLI flag experimental.")
    );

    // Answering Yes approves the plan so tasks can populate without spawning a worker.
    db2.answer_operator_question_from(
        &qid,
        boss_protocol::OperatorAnswer::YesNo { value: true },
        db2.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    let approved2 = db2.project_plan_for_design_task(&design2).unwrap().unwrap();
    assert!(!db2.project_plan_requires_editorial_approval(&approved2, true).unwrap());
    assert_eq!(approved2.review.status, ProjectPlanReviewStatus::Approved);
}

#[test]
fn merge_observed_without_head_sha_clears_approval_and_falls_back_to_owner_card() {
    let (_dir, db, design, execution) = fixture();
    let pr_url = "https://github.com/spinyfin/mono/pull/999";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'head-1' WHERE id = ?1",
            params![design, pr_url],
        )
        .unwrap();
    let prop = submit_with_bg(&db, &design, &execution, &plan("Plan missing merged head"), "no-head-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Defer scope signoff to Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep CLI flag experimental.".into()],
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();
    assert!(
        db.record_design_plan_merge_approval(&design, &prop.id, pr_url, "head-1", "board_card")
            .unwrap()
    );

    // Merge probe reported no head SHA: must NOT fall back to the stored task head.
    db.observe_chore_pr_merged_with_plan_gate_at_head(&design, pr_url, None, true)
        .unwrap();

    assert_eq!(task(&db, &design).status, TaskStatus::Done);
    let post_merge = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(post_merge.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(
        post_merge.review.merge_approval.is_none(),
        "merge approval must be cleared when no merged head SHA was observed"
    );
    assert!(
        post_merge.review.escalation_question_id.is_some(),
        "missing merged head SHA must fall through to the owner disclosure card"
    );
}

#[test]
fn project_plan_merge_approval_kill_switch_restores_legacy_behavior_and_converts_in_flight_rows() {
    let (_dir, db, design, execution) = fixture();
    assert!(db.project_plan_merge_approval_enabled().unwrap());
    assert!(editorial_review_guidance_with_flags(true, true, true, true).contains("--verdict merge-signoff"));

    submit_with_bg(&db, &design, &execution, &plan("In-flight signoff"), "ks-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Defer scope signoff to Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec!["Decision S1: Use single table.".into()],
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();

    // Turning the kill switch OFF converts the in-flight AwaitingMergeApproval design
    // back into an Escalated owner Yes/No decision card and blocks the design until answered.
    db.set_project_plan_merge_approval(false).unwrap();
    assert!(!db.project_plan_merge_approval_enabled().unwrap());
    let legacy_guidance = editorial_review_guidance_with_flags(false, true, true, true);
    assert!(!legacy_guidance.contains("--verdict merge-signoff"));
    assert!(legacy_guidance.contains("use `--verdict escalate` with a yes/no question"));
    assert!(legacy_guidance.contains("**raise them to the owner** as a card using `--verdict escalate`"));

    let rolled_back = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(rolled_back.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(rolled_back.review.escalation_question_id.is_some());
    assert_eq!(task(&db, &design).status, TaskStatus::Blocked);
    assert_eq!(
        task(&db, &design).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );

    // New MergeSignoff verdicts are refused while the kill switch is OFF.
    let (_dir2, db2, design2, exec2) = fixture();
    db2.set_project_plan_merge_approval(false).unwrap();
    submit_with_bg(&db2, &design2, &exec2, &plan("Refused signoff"), "ks-2");
    let b2 = claim_review_event(&db2, &design2);
    let refused = db2.resolve_structured_gatekeeper_event(
        &b2,
        &review_outcome("Attempt merge-signoff while disabled."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec![],
        },
    );
    assert!(refused.is_err());
}

#[test]
fn merge_gates_follow_kill_switches_for_unapproved_plans() {
    let (_dir, db, design, exec) = fixture();
    let pr_url = "https://github.com/spinyfin/mono/pull/5366";
    submit_with_bg(&db, &design, &exec, &plan("Switch coverage"), "switch-head");
    for status in ["pending", "changes_requested", "escalated", "awaiting_merge_approval"] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE project_plan_proposals SET review_status = ?2 WHERE design_task_id = ?1",
                params![design, status],
            )
            .unwrap();
        for (coordinator, merge_approval) in [(true, true), (false, true), (true, false), (false, false)] {
            // Mirror the flag directly to cover the transient AwaitingMergeApproval
            // state as well as the Escalated state produced by rollback.
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO metadata(key, value) VALUES ('project_plan_merge_approval', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [merge_approval.to_string()],
                )
                .unwrap();
            let bypassed = !coordinator || !merge_approval;
            assert_eq!(
                matches!(
                    db.preflight_design_plan_merge_signoff(&design, pr_url, true, coordinator)
                        .unwrap(),
                    crate::project_plans::DesignPlanMergePreflight::NotRequired
                ),
                bypassed,
                "preflight: {status}, coordinator={coordinator}, merge_approval={merge_approval}"
            );
            assert_eq!(
                db.design_plan_merge_signoff_allows_continuation(&design, pr_url, Some("switch-head"), coordinator)
                    .unwrap(),
                bypassed,
                "continuation: {status}, coordinator={coordinator}, merge_approval={merge_approval}"
            );
        }
    }
}

#[test]
fn editorial_escalation_examples_follow_merge_approval_mode() {
    let current = editorial_review_guidance_with_flags(true, true, true, true);
    assert!(current.contains("unresolved non-size/scope blocker"));
    let legacy = editorial_review_guidance_with_flags(false, true, true, true);
    assert!(legacy.contains("such as plan size, scope decisions, or an ambiguous brief"));
    assert!(!legacy.contains("non-size/scope blocker"));
}

#[test]
fn delivery_refusals_state_real_reason_and_end_turn_instruction() {
    let instruction = "Do not sleep or poll, and do not declare yourself blocked; end your turn now, and the decision will be sent to you.";

    // Case 1: pending plan.
    let (_dir, db, design, execution) = fixture();
    assert_eq!(
        db.awaiting_project_plan_decision_for_execution(&execution, true)
            .unwrap(),
        None,
        "design with no plan submitted must not report awaiting a decision"
    );
    submit_with_bg(&db, &design, &execution, &plan("Pending plan"), "pending-1");
    let pending_refusal = submit_run_done_delivered(&db, &execution, "done-pending");
    assert_eq!(pending_refusal.state, ProposalState::Rejected);
    let reason = pending_refusal.decision_reason.as_deref().unwrap();
    assert!(reason.contains("round 1 of 3"), "{reason}");
    assert!(reason.contains(instruction), "{reason}");
    assert!(
        db.awaiting_project_plan_decision_for_execution(&execution, true)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        db.awaiting_project_plan_decision_for_execution(&execution, false)
            .unwrap(),
        None
    );

    // Round 1: request changes -> worker must act, so awaiting decision is None.
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Split storage."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec!["Split storage.".into()],
            question: None,
        },
    )
    .unwrap();
    assert_eq!(
        db.awaiting_project_plan_decision_for_execution(&execution, true)
            .unwrap(),
        None,
        "changes_requested requires worker action and must not suppress nudges"
    );

    // Round 2 of 3: explicit coordinator escalation for an owner question (NOT cap hit).
    submit_with_bg(&db, &design, &execution, &plan("Round 2 plan"), "pending-2");
    let binding2 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding2,
        &review_outcome("Needs owner call."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec![],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve bundled scope?".into(),
                explanation: "Context:\nTwo items bundled.\nYes:\nApprove.\nNo:\nReturn.\nRecommendation:\nNo.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let esc_refusal = submit_run_done_delivered(&db, &execution, "done-escalated-q");
    assert_eq!(esc_refusal.state, ProposalState::Rejected);
    let reason = esc_refusal.decision_reason.as_deref().unwrap();
    assert!(reason.contains("round 2 of 3"), "{reason}");
    assert!(
        reason.contains("question that needs the owner"),
        "expected owner-question reason, got: {reason}"
    );
    assert!(
        !reason.contains("editorial review cap"),
        "must not claim review cap was reached on round 2 of 3: {reason}"
    );
    assert!(reason.contains(instruction), "{reason}");
    assert!(
        db.awaiting_project_plan_decision_for_execution(&execution, true)
            .unwrap()
            .is_some()
    );
    let replacement = submit_with_bg(&db, &design, &execution, &plan("Replacement"), "replace-esc");
    assert_eq!(replacement.state, ProposalState::Rejected);
    assert!(
        replacement.decision_reason.as_deref().unwrap().contains(instruction),
        "{:?}",
        replacement.decision_reason
    );

    // Case 2: legacy round-limit card with convergence review disabled.
    let (_dir2, db2, design2, execution2) = fixture();
    db2.set_project_plan_convergence_review(false).unwrap();
    for round in 1..=DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            &db2,
            &design2,
            &execution2,
            &plan(&format!("Cap plan r{round}")),
            &format!("cap-{round}"),
        );
        let b = claim_review_event(&db2, &design2);
        db2.resolve_structured_gatekeeper_event(
            &b,
            &review_outcome("Still needs split."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Split further.".into()],
                question: None,
            },
        )
        .unwrap();
    }
    let cap_refusal = submit_run_done_delivered(&db2, &execution2, "done-cap");
    assert_eq!(cap_refusal.state, ProposalState::Rejected);
    let reason = cap_refusal.decision_reason.as_deref().unwrap();
    assert!(reason.contains("editorial review cap"), "{reason}");
    assert!(reason.contains("round 3 of 3"), "{reason}");
    assert!(reason.contains(instruction), "{reason}");

    // Case 3: awaiting merge approval with merge signoff turned off.
    let (_dir3, db3, design3, execution3) = fixture();
    submit_with_bg(&db3, &design3, &execution3, &plan("Merge signoff plan"), "ms-1");
    let b3 = claim_review_event(&db3, &design3);
    db3.resolve_structured_gatekeeper_event(
        &b3,
        &review_outcome("Disclose S1."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep v1 local.".into()],
        },
    )
    .unwrap();
    db3.connect()
        .unwrap()
        .execute(
            "INSERT INTO metadata(key, value) VALUES ('project_plan_merge_approval', 'false')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )
        .unwrap();
    let ms_refusal = submit_run_done_delivered(&db3, &execution3, "done-ms");
    assert_eq!(ms_refusal.state, ProposalState::Rejected);
    let reason = ms_refusal.decision_reason.as_deref().unwrap();
    assert!(reason.contains("size and scope disclosures"), "{reason}");
    assert!(reason.contains(instruction), "{reason}");
    assert!(
        db3.awaiting_project_plan_decision_for_execution(&execution3, true)
            .unwrap()
            .is_some()
    );
}

#[test]
fn engine_driven_escalations_do_not_claim_the_review_raised_a_question() {
    let instruction = "Do not sleep or poll, and do not declare yourself blocked; end your turn now, and the decision will be sent to you.";
    let owner_question = "question that needs the owner";

    // Stalled-review retry cap: coordinator never returned Escalate.
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Stalled plan"), "stalled-1");
    let event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    db.promote_gatekeeper_event_passthrough(&event.id, boss_protocol::GatekeeperDisposition::PassthroughTimeout)
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET review_attempts = ?2 WHERE design_task_id = ?1",
            params![design, MAX_REVIEW_ATTEMPTS],
        )
        .unwrap();
    assert!(db.enqueue_project_plan_reviews().unwrap().is_empty());
    let stalled = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stalled.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(
        stalled
            .review
            .history
            .last()
            .is_some_and(|round| { round.verdict == ProjectPlanReviewVerdict::Escalate && round.event_id.is_none() }),
        "stalled-review history round must lack a coordinator event_id: {:?}",
        stalled.review.history
    );
    let stalled_refusal = submit_run_done_delivered(&db, &execution, "done-stalled");
    assert_eq!(stalled_refusal.state, ProposalState::Rejected);
    let reason = stalled_refusal.decision_reason.as_deref().unwrap();
    assert!(
        !reason.contains(owner_question),
        "stalled-review escalation must not claim the review raised a question: {reason}"
    );
    assert!(
        reason.contains("Background coordinator editorial review failed"),
        "stalled-review refusal must use the stored summary: {reason}"
    );
    assert!(reason.contains(instruction), "{reason}");
    assert!(!reason.contains(".;"), "{reason}");

    // Merged design with a still-unapproved plan.
    let (_dir2, db2, design2, execution2) = fixture();
    submit_with_bg(&db2, &design2, &execution2, &plan("Merged pending"), "merged-1");
    db2.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design2])
        .unwrap();
    db2.observe_chore_pr_merged_with_plan_gate(&design2, "https://github.com/o/r/pull/7", true)
        .unwrap();
    let merged = db2.project_plan_for_design_task(&design2).unwrap().unwrap();
    assert_eq!(merged.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(
        merged
            .review
            .history
            .last()
            .is_some_and(|round| { round.verdict == ProjectPlanReviewVerdict::Escalate && round.event_id.is_none() }),
        "merged-design history round must lack a coordinator event_id: {:?}",
        merged.review.history
    );
    let merged_reason = db2
        .unapproved_project_plan_blocker_for_execution(&execution2, true)
        .unwrap()
        .expect("merged unapproved plan must refuse delivery");
    assert!(
        !merged_reason.contains(owner_question),
        "merged-design escalation must not claim the review raised a question: {merged_reason}"
    );
    assert!(
        merged_reason.contains("Design PR merged while the stored plan was still awaiting editorial approval"),
        "merged-design refusal must use the stored summary: {merged_reason}"
    );
    assert!(merged_reason.contains(instruction), "{merged_reason}");
}

#[test]
fn design_revision_that_did_not_submit_pending_plan_is_not_held_and_is_not_promised_delivery() {
    let instruction = "Do not sleep or poll, and do not declare yourself blocked; end your turn now, and the decision will be sent to you.";
    let not_routed = "This run did not submit that plan and will not receive the decision";

    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Pending plan"), "pending-1");
    assert!(
        db.awaiting_project_plan_decision_for_execution(&execution, true)
            .unwrap()
            .is_some(),
        "submitting run must be held while the plan is pending"
    );

    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design).product_id)
                .project_id(task(&db, &design).project_id.unwrap())
                .name("Revise design while plan pending")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active', pr_url = 'https://github.com/o/r/pull/7', pr_head_sha = 'head-1' WHERE id = ?1",
            rusqlite::params![revision.id, design],
        )
        .unwrap();
    let rev_exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    assert_eq!(
        db.awaiting_project_plan_decision_for_execution(&rev_exec.id, true)
            .unwrap(),
        None,
        "a revision that did not submit the pending plan must not be held for a decision that is not routed to it"
    );

    let refusal = submit_run_done_delivered(&db, &rev_exec.id, "done-revision");
    assert_eq!(refusal.state, ProposalState::Rejected);
    let reason = refusal.decision_reason.as_deref().unwrap();
    assert!(reason.contains(not_routed), "{reason}");
    assert!(
        !reason.contains(instruction),
        "must not promise delivery to a run that will not receive it: {reason}"
    );
}

#[test]
fn unrequested_scope_review_guidance_covers_open_questions_removals_and_kill_switch() {
    let on = editorial_review_guidance_with_flags(true, true, true, true);
    assert!(on.contains("A question in the brief (\"whether X\", \"should we X\") is not a request for X"));
    assert!(on.contains("option not taken"));
    assert!(on.contains("including one introduced to answer an open question in the brief or placed in its own PR"));
    assert!(on.contains("return `request-changes` so the design worker removes it; do not pass it to the owner"));
    assert!(on.contains(
        "Something the user asked for later (quoted in the doc with where they asked) is not unrequested and is not removed by this rule"
    ));
    assert!(on.contains("it stays listed as a scope decision and goes to signoff as before"));
    assert!(on.contains("That later ask is not itself approval"));
    assert!(
        on.contains("yet states \"Scope changes: None\" or omits it as a scope addition explaining why it is required")
    );
    assert!(on.contains("removing an unrequested addition from an earlier draft"));
    assert!(on.contains("removing something nobody asked for is not a scope change, needs no approval, and must not be listed as a decision"));
    assert!(
        on.contains("removing something the user did ask for still is a scope change and still requires a decision")
    );
    assert!(on.contains(EDITORIAL_REVIEW_UNREQUESTED_SCOPE_APPROVE_CLAUSE));
    assert!(!on.contains(EDITORIAL_REVIEW_SCOPE_APPROVE_CLAUSE));

    let off = editorial_review_guidance_with_flags(true, false, true, true);
    assert!(off.contains("Also check `## Scope vs. the ask` against the project goal or design brief:"));
    assert!(off.contains(EDITORIAL_REVIEW_SCOPE_APPROVE_CLAUSE));
    assert!(!off.contains(EDITORIAL_REVIEW_UNREQUESTED_SCOPE_APPROVE_CLAUSE));
    assert!(!off.contains("A question in the brief"));
    assert!(!off.contains("Something the user asked for later"));
    assert!(!off.contains("removing something nobody asked for"));

    let on_no_merge = editorial_review_guidance_with_flags(false, true, true, true);
    assert!(on_no_merge.contains("do not pass it to the owner via `--verdict escalate`"));
    assert!(!on_no_merge.contains("--verdict merge-signoff"));
    assert!(on_no_merge.contains("use `--verdict escalate`"));
}

#[test]
fn approval_cards_and_merge_signoff_surface_human_steps() {
    let (_dir, db, design, execution) = fixture();
    let mut plan = large_plan_with_entries(1, 2, 0);
    plan.entries.push(ProjectPlanEntry {
        target_repo_remote_url: None,
        id: None,
        handle: Some("testflight-setup".to_owned()),
        title: "Set up TestFlight".to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec![],
        likely_changed_files: vec![],
        estimated_changed_files: 0,
        estimated_changed_lines: 0,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: "Required manual setup.".to_owned(),
        description: "Create records and secrets.".to_owned(),
        ordinal: Some(2),
        deferred: false,
        human_step: Some(boss_protocol::ProjectPlanHumanStep {
            action: "Create app record, provisioning profile, and four Buildkite secrets.".to_owned(),
            why_required: "Pipeline ships inert without them.".to_owned(),
            why_human: "Requires Apple Developer and Buildkite sign-in.".to_owned(),
            done_when: "All records and secrets exist.".to_owned(),
        }),
    });
    let mut deferred_setup = plan.entries[1].clone();
    deferred_setup.handle = Some("deferred-setup".to_owned());
    deferred_setup.title = "Configure a future TestFlight lane".to_owned();
    deferred_setup.deferred = true;
    plan.entries.push(deferred_setup);

    submit_with_bg(&db, &design, &execution, &plan, "plan-human-signoff");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Defer scope decision to Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec!["Decision S1: Ship TestFlight lane manually configured.".to_owned()],
        },
    )
    .unwrap();

    let projected = task(&db, &design)
        .design_plan_signoff
        .expect("expected design_plan_signoff");
    assert_eq!(projected.human_steps.len(), 1);
    assert_eq!(projected.human_steps[0].title, "Set up TestFlight");
    assert!(projected.approval_statement.contains("1 human task assigned to you"));
    assert!(!projected.approval_statement.contains("2 human tasks"));
    assert!(
        !projected
            .approval_statement
            .contains("Configure a future TestFlight lane")
    );

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    let round_limit_card = RoundLimit::from_stored("TestFlight design", &stored, false).card();
    assert!(
        round_limit_card
            .question
            .explanation
            .contains("[Owner action — human task] Set up TestFlight")
    );
    let merged_card = build_merged_design_plan_question("TestFlight design", Some(&stored.plan));
    assert!(
        merged_card
            .question
            .explanation
            .contains("[Owner action — human task] Set up TestFlight")
    );
}

#[test]
fn human_only_small_plan_requires_merge_signoff_without_size_or_scope() {
    use boss_protocol::DesignPlanMergeSignoffState;

    let (_dir, db, design, execution) = fixture();
    let mut plan = large_plan_with_entries(1, 2, 0);
    plan.notes = "One code task plus the required manual setup.".to_owned();
    plan.entries.push(ProjectPlanEntry {
        target_repo_remote_url: None,
        id: None,
        handle: Some("apple-setup".to_owned()),
        title: "Create the App Store Connect app record".to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec![],
        likely_changed_files: vec![],
        estimated_changed_files: 0,
        estimated_changed_lines: 0,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: "Required before the release pipeline can run.".to_owned(),
        description: "Create the app record and accept the agreements.".to_owned(),
        ordinal: Some(2),
        deferred: false,
        human_step: Some(boss_protocol::ProjectPlanHumanStep {
            action: "Create the App Store Connect app record.".to_owned(),
            why_required: "Uploads cannot run without the app record.".to_owned(),
            why_human: "Requires App Store Connect sign-in.".to_owned(),
            done_when: "The app record exists and agreements are accepted.".to_owned(),
        }),
    });

    submit_with_bg(&db, &design, &execution, &plan, "plan-human-only");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("All checks passed; owner must review the human step."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec![],
        },
    )
    .unwrap();

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::AwaitingMergeApproval);
    let disclosures = stored.review.merge_disclosures.as_ref().unwrap();
    assert!(!disclosures.size_signoff_required);
    assert!(disclosures.scope_decisions.is_empty());

    let projected = task(&db, &design)
        .design_plan_signoff
        .expect("expected design_plan_signoff");
    assert_eq!(projected.state, DesignPlanMergeSignoffState::PendingMerge);
    assert_eq!(projected.human_steps.len(), 1);
    assert_eq!(
        projected.human_steps[0].title,
        "Create the App Store Connect app record"
    );
    assert_eq!(
        projected.human_steps[0].action,
        "Create the App Store Connect app record."
    );
    assert_eq!(
        projected.human_steps[0].why_required,
        "Uploads cannot run without the app record."
    );
    assert_eq!(
        projected.human_steps[0].why_human,
        "Requires App Store Connect sign-in."
    );
    assert_eq!(
        projected.human_steps[0].done_when,
        "The app record exists and agreements are accepted."
    );
    assert!(!projected.approval_statement.contains("0 scope decisions"));
    assert!(
        projected
            .approval_statement
            .contains("this 1-task implementation plan and 1 human task assigned to you")
    );

    // With the kill switch off, materialisation omits the step, so the signoff
    // must not promise it.
    db.set_project_plan_human_steps(false).unwrap();
    let flag_off = task(&db, &design)
        .design_plan_signoff
        .expect("expected design_plan_signoff");
    assert!(flag_off.human_steps.is_empty());
    assert!(!flag_off.approval_statement.contains("human task"));
    assert!(
        flag_off
            .approval_statement
            .contains("this 1-task implementation plan for commit")
    );
}

#[test]
fn plain_approve_is_refused_for_plan_with_in_scope_human_step() {
    let (_dir, db, design, execution) = fixture();
    let mut plan = large_plan_with_entries(1, 2, 0);
    plan.entries.push(ProjectPlanEntry {
        target_repo_remote_url: None,
        id: None,
        handle: Some("apple-setup".to_owned()),
        title: "Create the App Store Connect app record".to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec![],
        likely_changed_files: vec![],
        estimated_changed_files: 0,
        estimated_changed_lines: 0,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: "Required before the release pipeline can run.".to_owned(),
        description: "Create the app record and accept the agreements.".to_owned(),
        ordinal: Some(2),
        deferred: false,
        human_step: Some(boss_protocol::ProjectPlanHumanStep {
            action: "Create the App Store Connect app record.".to_owned(),
            why_required: "Uploads cannot run without the app record.".to_owned(),
            why_human: "Requires App Store Connect sign-in.".to_owned(),
            done_when: "The app record exists and agreements are accepted.".to_owned(),
        }),
    });
    submit_with_bg(&db, &design, &execution, &plan, "plan-human-approve");
    let binding = claim_review_event(&db, &design);
    let err = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Approve without showing the owner the human step."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("cannot use --verdict approve"), "{err:#}");
}

#[test]
fn human_steps_flag_off_refuses_new_plan_submissions() {
    let (_dir, db, design, execution) = fixture();
    db.set_project_plan_human_steps(false).unwrap();
    let mut plan = large_plan_with_entries(1, 2, 0);
    plan.entries.push(ProjectPlanEntry {
        target_repo_remote_url: None,
        id: None,
        handle: Some("apple-setup".to_owned()),
        title: "Create the App Store Connect app record".to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec![],
        likely_changed_files: vec![],
        estimated_changed_files: 0,
        estimated_changed_lines: 0,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: "Required before the release pipeline can run.".to_owned(),
        description: "Create the app record and accept the agreements.".to_owned(),
        ordinal: Some(2),
        deferred: false,
        human_step: Some(boss_protocol::ProjectPlanHumanStep {
            action: "Create the App Store Connect app record.".to_owned(),
            why_required: "Uploads cannot run without the app record.".to_owned(),
            why_human: "Requires App Store Connect sign-in.".to_owned(),
            done_when: "The app record exists and agreements are accepted.".to_owned(),
        }),
    });
    let proposal = submit_with_bg(&db, &design, &execution, &plan, "plan-human-flag-off");
    assert_eq!(proposal.state, ProposalState::Rejected);
    let reason = proposal.decision_reason.unwrap_or_default();
    assert!(reason.contains("project_plan_human_steps"), "{reason}");
    assert!(reason.contains("remove this entry"), "{reason}");
}
