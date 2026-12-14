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
