//! The owner decides on a plan card after the design run waiting for it stopped.

use super::*;
use boss_protocol::{
    OperatorAnswer, OperatorQuestionStatus, RunDoneOutcome, RunDoneProposalPayload, WorkerFailureBasis,
};

/// A design whose plan is on an owner card, with its submitting run live.
fn escalated() -> (tempfile::TempDir, WorkDb, String, String, String) {
    let (dir, db, design, execution) = fixture();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    submit_with_bg(&db, &design, &execution, &plan("Seven PRs"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Ask the owner whether to approve seven PRs."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Cut the plan to four PRs.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Build seven PRs?".into(),
                explanation: "Context:\nThe plan has seven PRs.\nYes:\nBuild seven.\nNo:\nCut the plan to four.\nRecommendation:\nI recommend No.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let card = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    (dir, db, design, execution, card)
}

/// The run declares itself blocked and ends.
fn stop(db: &WorkDb, work_item_id: &str, execution_id: &str) {
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Waited for the owner's decision.".into(),
        question: None,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id,
            work_item_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: execution_id,
        },
        ProposalApplyFlags::default(),
    )
    .unwrap()
    .unwrap();
    db.record_worker_failure_with_gatekeeper(
        execution_id,
        "worker declared it could not complete",
        WorkerFailureBasis::DeclaredBlocked,
        false,
    )
    .unwrap()
    .unwrap();
}

fn set_status(db: &WorkDb, execution_id: &str, status: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = ?2 WHERE id = ?1",
            params![execution_id, status],
        )
        .unwrap();
}

fn answer(db: &WorkDb, card: &str, value: bool) {
    db.answer_operator_question_from(
        card,
        OperatorAnswer::YesNo { value },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
}

fn pending_runs(db: &WorkDb, work_item_id: &str) -> Vec<String> {
    db.list_executions(Some(work_item_id))
        .unwrap()
        .into_iter()
        .filter(|execution| {
            matches!(
                execution.status,
                ExecutionStatus::Ready | ExecutionStatus::Queued | ExecutionStatus::WaitingDependency
            )
        })
        .map(|execution| execution.id)
        .collect()
}

fn open_questions(db: &WorkDb, work_item_id: &str) -> Vec<String> {
    db.list_operator_questions(work_item_id)
        .unwrap()
        .into_iter()
        .filter(|record| record.status == OperatorQuestionStatus::Open)
        .map(|record| record.question.text)
        .collect()
}

/// The recovery pass, then the product reconciler, both before any dispatch.
fn sweep(db: &WorkDb, design: &str) {
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    db.reconcile_product_executions(&task(db, design).product_id).unwrap();
}

#[test]
fn no_after_the_run_stopped_queues_the_revision_and_raises_no_second_card() {
    let (_dir, db, design, execution, card) = escalated();
    stop(&db, &design, &execution);

    answer(&db, &card, false);
    let queued = pending_runs(&db, &design);
    assert_eq!(queued.len(), 1, "queued in the answer transaction");
    sweep(&db, &design);

    assert_eq!(pending_runs(&db, &design), queued);
    assert_eq!(open_questions(&db, &design), Vec::<String>::new());
    let revised = task(&db, &design);
    assert_eq!(revised.status, TaskStatus::Todo);
    assert!(revised.autostart);
    for expected in [
        "**Question asked:** Build seven PRs?",
        "**Answer:** No",
        "**What No means:** Cut the plan to four.",
        "Cut the plan to four PRs.",
        "do not ask it again",
    ] {
        assert!(revised.description.contains(expected), "{}", revised.description);
    }
    assert!(db.project_plan_returned_for_revision(&design).unwrap());
}

#[test]
fn a_new_stop_of_the_restarted_run_still_raises_its_card() {
    let (_dir, db, design, execution, card) = escalated();
    stop(&db, &design, &execution);
    answer(&db, &card, false);
    let next = pending_runs(&db, &design).remove(0);
    db.start_execution_run(&next, "worker", "session-2", "lease-2", "workspace", "/tmp/workspace")
        .unwrap();

    stop(&db, &design, &next);
    sweep(&db, &design);

    assert_eq!(open_questions(&db, &design).len(), 1);
}

#[test]
fn yes_after_the_run_stopped_returns_the_design_to_review() {
    let (_dir, db, design, execution, card) = escalated();
    stop(&db, &design, &execution);

    answer(&db, &card, true);
    sweep(&db, &design);

    assert_eq!(task(&db, &design).status, TaskStatus::InReview);
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
    assert_eq!(open_questions(&db, &design), Vec::<String>::new());
}

#[test]
fn dismissal_after_the_run_stopped_parks_the_card_without_a_stop_card() {
    let (_dir, db, design, execution, card) = escalated();
    stop(&db, &design, &execution);

    db.dismiss_operator_question_from(&design, Some(&card), Some("not now"), "human", None)
        .unwrap();
    sweep(&db, &design);
    assert_eq!(task(&db, &design).blocked_reason.as_deref(), Some("question_dismissed"));

    // Releasing the item later does not bring the old stop back either.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'todo', blocked_reason = NULL, autostart = 1 WHERE id = ?1",
            [&design],
        )
        .unwrap();
    db.reconcile_declared_incomplete_decisions(false).unwrap();

    assert_eq!(open_questions(&db, &design), Vec::<String>::new());
}

#[test]
fn an_answer_while_the_run_is_live_starts_no_second_run() {
    for value in [true, false] {
        let (_dir, db, design, execution, card) = escalated();

        answer(&db, &card, value);
        sweep(&db, &design);

        assert_eq!(task(&db, &design).status, TaskStatus::Active);
        assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
        assert_eq!(open_questions(&db, &design), Vec::<String>::new());
        assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Running);
    }
}

#[test]
fn switched_off_the_answer_is_followed_by_the_stale_stop_card() {
    let (_dir, db, design, execution, card) = escalated();
    db.set_metadata("design_plan_answer_restart", "false").unwrap();
    stop(&db, &design, &execution);

    answer(&db, &card, false);
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
    db.reconcile_declared_incomplete_decisions(false).unwrap();

    assert_eq!(open_questions(&db, &design).len(), 1);
}

#[test]
fn a_linked_revision_carries_out_no_and_the_design_is_neither_stopped_nor_parked() {
    let (_dir, db, design, execution, card) = escalated();
    stop(&db, &design, &execution);
    let parent = task(&db, &design);
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(parent.product_id)
                .project_id(parent.project_id.unwrap())
                .name("Redo the design plan")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'blocked',
             blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id = ?1",
            params![revision.id, design],
        )
        .unwrap();
    let asking = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    crate::question_dedup::link_to_existing_question_with_pending(
        &db.connect().unwrap(),
        None,
        &card,
        &revision.id,
        &asking.id,
        "wp_linked",
        &OperatorQuestion {
            text: "Build seven PRs?".into(),
            explanation:
                "Context:\nSame decision.\nYes:\nBuild seven.\nNo:\nCut to four.\nRecommendation:\nI recommend No."
                    .into(),
            answer_type: OperatorAnswerType::YesNo,
        },
    )
    .unwrap();

    answer(&db, &card, false);
    sweep(&db, &design);

    assert_eq!(task(&db, &design).status, TaskStatus::InReview);
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
    assert_eq!(open_questions(&db, &design), Vec::<String>::new());
    let redo = pending_runs(&db, &revision.id);
    assert_eq!(redo.len(), 1, "the revision does the redesign");

    // A later question from that revision lands on items nobody parked.
    db.start_execution_run(
        &redo[0],
        "worker",
        "session-2",
        "lease-2",
        "workspace",
        "/tmp/workspace",
    )
    .unwrap();
    stop(&db, &revision.id, &redo[0]);
    assert_eq!(open_questions(&db, &revision.id).len(), 1);
    for id in [&design, &revision.id] {
        assert!(!db.get_work_item(id).map(is_parked).unwrap(), "{id}");
    }
}

fn is_parked(item: boss_protocol::WorkItem) -> bool {
    match item {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task.is_parked(),
        other => panic!("expected task, got {other:?}"),
    }
}
