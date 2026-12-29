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
    // Exercise the legacy design restart policy when PR continuations are disabled.
    db.set_metadata("stopped_work_continuation", "false").unwrap();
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
        "**Context of the question:** The plan has seven PRs.",
        "**What No means:** Cut the plan to four.",
        "Cut the plan to four PRs.",
        "do not ask it again",
    ] {
        assert!(revised.description.contains(expected), "{}", revised.description);
    }
    for forbidden in ["Build seven.", "Yes:"] {
        assert!(
            !revised.description.contains(forbidden),
            "brief leaked `{forbidden}`: {}",
            revised.description
        );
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
    let audit_bases: Vec<String> = {
        let conn = db.connect().unwrap();
        let mut stmt = conn
            .prepare("SELECT basis FROM task_status_audit WHERE work_item_id = ?1")
            .unwrap();
        stmt.query_map([&design], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert!(
        audit_bases
            .iter()
            .any(|basis| basis == "project_plan_escalation_owner_rejected_restore"),
        "expected rejected restore audit basis, got {audit_bases:?}"
    );
    assert!(
        !audit_bases
            .iter()
            .any(|basis| basis == "project_plan_escalation_owner_approved_restore"),
        "No handled by linked revision must not be audited as owner-approved: {audit_bases:?}"
    );
}

#[test]
fn returned_design_that_loses_its_queued_run_can_be_reconciled_and_started_again() {
    let (_dir, db, design, execution, card) = escalated();
    let expected_pr = task(&db, &design).pr_url.expect("design has bound PR");
    stop(&db, &design, &execution);
    answer(&db, &card, false);
    let queued = pending_runs(&db, &design);
    assert_eq!(queued.len(), 1);
    assert_eq!(
        db.get_execution(&queued[0]).unwrap().pr_url.as_deref(),
        Some(expected_pr.as_str())
    );

    // Abandon the never-started queued run; the reconciler must replace it
    // (not skip it in `insert_fresh` due to the bound PR) and stamp pr_url.
    set_status(&db, &queued[0], "abandoned");
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());

    // Admission facts must not report a bound-PR refusal while changes_requested.
    let facts = db.dispatch_admission_facts(&design).unwrap();
    assert!(
        facts.ineligible_reason.is_none(),
        "expected eligible returned design, got {:?}",
        facts.ineligible_reason
    );

    // The reconciler replaces the lost run and stamps pr_url.
    db.reconcile_product_executions(&task(&db, &design).product_id).unwrap();
    let reconciled = pending_runs(&db, &design);
    assert_eq!(reconciled.len(), 1, "reconciler must replace lost run");
    assert_eq!(
        db.get_execution(&reconciled[0]).unwrap().pr_url.as_deref(),
        Some(expected_pr.as_str())
    );

    // Lose it again and verify explicit start also succeeds.
    set_status(&db, &reconciled[0], "cancelled");
    let restarted = db
        .request_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&design)
                .explicit_start(true)
                .build(),
        )
        .unwrap();
    assert_eq!(restarted.pr_url.as_deref(), Some(expected_pr.as_str()));
    assert_eq!(pending_runs(&db, &design), vec![restarted.id]);

    // An open revision takes write ownership of the PR (one writer per PR).
    let parent = task(&db, &design);
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(parent.product_id)
                .project_id(parent.project_id.unwrap())
                .name("Open revision")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'todo' WHERE id = ?1",
            params![revision.id, design],
        )
        .unwrap();
    assert!(
        !crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "bound_pr_owes_a_run must be false while an open revision holds the PR"
    );
}

#[test]
fn rerun_as_is_on_pr_bound_design_queues_run_with_no_plan_and_with_pending_plan() {
    for submit_pending_plan in [false, true] {
        let (_dir, db, design, execution) = fixture();
        let expected_pr = task(&db, &design).pr_url.expect("design has bound PR");
        set_status(&db, &execution, "ready");
        db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
            .unwrap();
        if submit_pending_plan {
            submit_with_bg(&db, &design, &execution, &plan("Pending plan"), "plan-pending");
            let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
            assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
        } else {
            assert!(db.project_plan_for_design_task(&design).unwrap().is_none());
        }

        stop(&db, &design, &execution);
        db.reconcile_declared_incomplete_decisions(false).unwrap();
        let card = db
            .list_operator_questions(&design)
            .unwrap()
            .into_iter()
            .find(|record| {
                record.status == OperatorQuestionStatus::Open
                    && record
                        .question
                        .id
                        .starts_with(boss_protocol::DECLARED_INCOMPLETE_QUESTION_ID_PREFIX)
            })
            .expect("expected declared-incomplete stop card")
            .question
            .id;

        db.answer_operator_question_from(
            &card,
            OperatorAnswer::MultipleChoice {
                value: "Re-run as is".into(),
            },
            db.pr_state_checker.as_ref(),
            "human",
            None,
            false,
        )
        .unwrap();

        let queued = pending_runs(&db, &design);
        assert_eq!(
            queued.len(),
            1,
            "Re-run as is must queue a runnable execution (submit_pending_plan={submit_pending_plan})"
        );
        assert_eq!(
            db.get_execution(&queued[0]).unwrap().pr_url.as_deref(),
            Some(expected_pr.as_str()),
            "Re-run execution must carry the design PR URL for positioning (submit_pending_plan={submit_pending_plan})"
        );
    }
}

fn create_revision(db: &WorkDb, design: &str, name: &str, status: &str) -> String {
    let parent = task(db, design);
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(parent.product_id)
                .project_id(parent.project_id.unwrap())
                .name(name)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = ?3 WHERE id = ?1",
            params![revision.id, design, status],
        )
        .unwrap();
    revision.id
}

fn declared_incomplete_card(db: &WorkDb, design: &str) -> String {
    db.list_operator_questions(design)
        .unwrap()
        .into_iter()
        .find(|record| {
            record.status == OperatorQuestionStatus::Open
                && record
                    .question
                    .id
                    .starts_with(boss_protocol::DECLARED_INCOMPLETE_QUESTION_ID_PREFIX)
        })
        .expect("expected declared-incomplete stop card")
        .question
        .id
}

fn answer_rerun_as_is(db: &WorkDb, card: &str) -> Result<()> {
    db.answer_operator_question_from(
        card,
        OperatorAnswer::MultipleChoice {
            value: "Re-run as is".into(),
        },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )?;
    Ok(())
}

#[test]
fn no_on_plan_card_with_in_review_revision_queues_a_run() {
    let (_dir, db, design, execution, card) = escalated();
    let expected_pr = task(&db, &design).pr_url.expect("design has bound PR");
    let _finished_rev = create_revision(&db, &design, "Finished doc revision", "in_review");
    stop(&db, &design, &execution);

    answer(&db, &card, false);

    let queued = pending_runs(&db, &design);
    assert_eq!(
        queued.len(),
        1,
        "finished in_review revision must not block plan-card No"
    );
    assert_eq!(
        db.get_execution(&queued[0]).unwrap().pr_url.as_deref(),
        Some(expected_pr.as_str())
    );
}

#[test]
fn no_on_plan_card_with_live_unlinked_revision_fails_visibly() {
    let (_dir, db, design, execution, card) = escalated();
    let _live_rev = create_revision(&db, &design, "Active unlinked revision", "todo");
    stop(&db, &design, &execution);

    let err = db
        .answer_operator_question_from(
            &card,
            OperatorAnswer::YesNo { value: false },
            db.pr_state_checker.as_ref(),
            "human",
            None,
            false,
        )
        .expect_err("live unlinked revision must fail plan-card No visibly");
    assert!(
        err.to_string().contains("live revision"),
        "expected live revision error, got {err:#}"
    );
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
    assert_eq!(open_questions(&db, &design).len(), 1, "plan card must remain open");
}

#[test]
fn rerun_as_is_with_in_review_revision_queues_a_run() {
    let (_dir, db, design, execution) = fixture();
    let expected_pr = task(&db, &design).pr_url.expect("design has bound PR");
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    let _finished_rev = create_revision(&db, &design, "Finished doc revision", "in_review");
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    answer_rerun_as_is(&db, &card).unwrap();

    let queued = pending_runs(&db, &design);
    assert_eq!(
        queued.len(),
        1,
        "finished in_review revision must not refuse Re-run as is"
    );
    assert_eq!(
        db.get_execution(&queued[0]).unwrap().pr_url.as_deref(),
        Some(expected_pr.as_str())
    );
}

#[test]
fn rerun_as_is_on_pr_bound_design_respects_kill_switch() {
    let (_dir, db, design, execution) = fixture();
    db.set_metadata("design_plan_answer_restart", "false").unwrap();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    // Even with a live unlinked revision present, flag OFF must neither refuse
    // the answer nor queue a bound-PR writer run.
    let _live_rev = create_revision(&db, &design, "Active unlinked revision", "todo");
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    answer_rerun_as_is(&db, &card).unwrap();

    assert_eq!(
        pending_runs(&db, &design),
        Vec::<String>::new(),
        "flag OFF must not queue a bound-PR writer run on Re-run as is"
    );
}

#[test]
fn prerequisite_gated_rerun_as_is_on_pr_bound_design_queues_waiting_run_and_promotes() {
    let (_dir, db, design, execution) = fixture();
    let expected_pr = task(&db, &design).pr_url.expect("design has bound PR");
    let parent = task(&db, &design);
    let prereq = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(parent.product_id)
                .project_id(parent.project_id.unwrap())
                .name("Unmet prerequisite")
                .build(),
        )
        .unwrap();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: design.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();

    answer_rerun_as_is(&db, &card).unwrap();

    let waiting = pending_runs(&db, &design);
    assert_eq!(
        waiting.len(),
        1,
        "gated Re-run as is must queue a waiting_dependency run"
    );
    let waiting_exec = db.get_execution(&waiting[0]).unwrap();
    assert_eq!(waiting_exec.status, ExecutionStatus::WaitingDependency);
    assert_eq!(waiting_exec.pr_url.as_deref(), Some(expected_pr.as_str()));

    // Clearing the prerequisite and reconciling promotes that waiting execution to ready.
    db.update_task(
        &prereq.id,
        boss_protocol::WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
        "human",
    )
    .unwrap();
    db.reconcile_product_executions(&task(&db, &design).product_id).unwrap();
    let promoted = db.get_execution(&waiting[0]).unwrap();
    assert_eq!(promoted.status, ExecutionStatus::Ready);
    assert_eq!(promoted.pr_url.as_deref(), Some(expected_pr.as_str()));
}

#[test]
fn rerun_as_is_on_parked_pr_bound_design_fails_visibly() {
    let (_dir, db, design, execution) = fixture();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    db.park_work_item_as_actor(&design, true, Some("parked for test"), "human")
        .unwrap();

    let err = answer_rerun_as_is(&db, &card).expect_err("parked PR-bound design Re-run as is must fail visibly");
    assert!(
        err.to_string().contains("not eligible for upkeep"),
        "expected upkeep eligibility error, got {err:#}"
    );
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
    assert_eq!(open_questions(&db, &design).len(), 1, "stop card must remain open");
    assert_eq!(task(&db, &design).status, TaskStatus::Blocked);
}

#[test]
fn orphaned_rerun_as_is_on_pr_bound_design_recovers_on_pr() {
    let (_dir, db, design, execution) = fixture();
    let expected_pr = task(&db, &design).pr_url.expect("design has bound PR");
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    answer_rerun_as_is(&db, &card).unwrap();
    let rerun = pending_runs(&db, &design).pop().expect("Re-run as is queues a run");
    db.start_execution_run(&rerun, "worker", "session2", "lease2", "workspace2", "/tmp/workspace2")
        .unwrap();
    // Simulate the re-run dying before completion.
    set_status(&db, &rerun, "orphaned");

    assert!(
        crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "answered declared-incomplete Restart decision must keep bound_pr_owes_a_run true until completion"
    );

    // Orphan-sweep recovery calls request_execution without allow_bound_pr_design_restart.
    let recovered = db
        .request_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&design)
                .build(),
        )
        .expect("recovery of orphaned stop-card re-run must not be refused");
    assert_eq!(recovered.kind, ExecutionKind::ProjectDesign);
    assert_eq!(recovered.status, ExecutionStatus::Ready);
    assert_eq!(recovered.pr_url.as_deref(), Some(expected_pr.as_str()));

    // Once a project_design execution completes after the decision, it no longer owes a run.
    let conn = db.connect().unwrap();
    let answered_at: i64 = conn
        .query_row(
            "SELECT CAST(answered_at AS INTEGER) FROM operator_questions WHERE id = ?1",
            [&card],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
        params![recovered.id, (answered_at - 1).to_string()],
    )
    .unwrap();
    assert!(
        crate::project_plans::bound_pr_owes_a_run(&conn, &design).unwrap(),
        "completed run stamped before answered_at must not clear bound_pr_owes_a_run"
    );
    conn.execute(
        "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
        params![recovered.id, (answered_at + 1).to_string()],
    )
    .unwrap();
    assert!(
        !crate::project_plans::bound_pr_owes_a_run(&conn, &design).unwrap(),
        "completed re-run must clear bound_pr_owes_a_run"
    );
}

#[test]
fn rerun_as_is_on_parked_non_pr_design_succeeds_without_queueing() {
    let (_dir, db, design, execution) = fixture();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&design])
        .unwrap();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    db.park_work_item_as_actor(&design, true, Some("parked for test"), "human")
        .unwrap();

    answer_rerun_as_is(&db, &card).expect("parked non-PR design Re-run as is must be accepted");
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
    let updated = task(&db, &design);
    assert_eq!(updated.status, TaskStatus::Todo);
    assert!(updated.autostart);
    assert!(updated.parked_at.is_some());
}

#[test]
fn saving_edited_brief_on_parked_pr_bound_design_keeps_edit_and_reopens_decision() {
    let (_dir, db, design, execution) = fixture();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    db.answer_operator_question_from(
        &card,
        OperatorAnswer::MultipleChoice {
            value: "Edit brief and re-run".into(),
        },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    db.park_work_item_as_actor(&design, true, Some("parked while editing"), "human")
        .unwrap();

    let new_brief = "Updated brief saved while parked.";
    db.update_task(
        &design,
        boss_protocol::WorkItemPatch {
            description: Some(new_brief.into()),
            ..Default::default()
        },
        "human",
    )
    .expect("saving an edited brief on a parked PR-bound design must not roll back");

    let updated = task(&db, &design);
    assert_eq!(updated.description, new_brief);
    assert_eq!(updated.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(updated.parked_at.is_some());
    assert_eq!(pending_runs(&db, &design), Vec::<String>::new());
    assert_eq!(open_questions(&db, &design).len(), 1, "decision card must reopen");
}

#[test]
fn orphaned_edit_brief_and_rerun_on_pr_bound_design_recovers_on_pr() {
    let (_dir, db, design, execution) = fixture();
    let expected_pr = task(&db, &design).pr_url.expect("design has bound PR");
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    db.answer_operator_question_from(
        &card,
        OperatorAnswer::MultipleChoice {
            value: "Edit brief and re-run".into(),
        },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    assert!(
        !crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "awaiting_brief_edit must not owe a run before a changed brief is saved"
    );

    db.update_task(
        &design,
        boss_protocol::WorkItemPatch {
            description: Some("Rewritten brief after stop card.".into()),
            ..Default::default()
        },
        "human",
    )
    .unwrap();
    let rerun = pending_runs(&db, &design)
        .pop()
        .expect("saving a changed brief queues a run");
    db.start_execution_run(&rerun, "worker", "session2", "lease2", "workspace2", "/tmp/workspace2")
        .unwrap();
    set_status(&db, &rerun, "orphaned");

    assert!(
        crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "orphaned Edit brief and re-run must keep bound_pr_owes_a_run true"
    );
    let recovered = db
        .request_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&design)
                .build(),
        )
        .expect("recovery of orphaned edited-brief re-run must not be refused");
    assert_eq!(recovered.kind, ExecutionKind::ProjectDesign);
    assert_eq!(recovered.status, ExecutionStatus::Ready);
    assert_eq!(recovered.pr_url.as_deref(), Some(expected_pr.as_str()));
}

#[test]
fn cancelled_rerun_clears_bound_pr_owes_a_run() {
    let (_dir, db, design, execution) = fixture();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    answer_rerun_as_is(&db, &card).unwrap();
    let rerun = pending_runs(&db, &design).pop().expect("Re-run as is queues a run");
    db.start_execution_run(&rerun, "worker", "session2", "lease2", "workspace2", "/tmp/workspace2")
        .unwrap();
    set_status(&db, &rerun, "cancelled");

    assert!(
        !crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "cancelled re-run must clear bound_pr_owes_a_run"
    );
}

#[test]
fn dismissed_second_stop_card_clears_bound_pr_owes_a_run() {
    let (_dir, db, design, execution) = fixture();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);

    answer_rerun_as_is(&db, &card).unwrap();
    let rerun = pending_runs(&db, &design).pop().expect("Re-run as is queues a run");
    db.start_execution_run(&rerun, "worker", "session2", "lease2", "workspace2", "/tmp/workspace2")
        .unwrap();
    stop(&db, &design, &rerun);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let second_card = declared_incomplete_card(&db, &design);
    assert_ne!(second_card, card);

    assert!(
        !crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "newer open stop card must clear bound_pr_owes_a_run"
    );

    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'dismissed' WHERE id = ?1",
            [&second_card],
        )
        .unwrap();
    assert!(
        !crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "dismissed second stop card must still clear bound_pr_owes_a_run"
    );
}

#[test]
fn parking_a_queued_rerun_keeps_the_decision_owing_a_run() {
    let (_dir, db, design, execution) = fixture();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);
    answer_rerun_as_is(&db, &card).unwrap();
    let rerun = pending_runs(&db, &design).pop().expect("Re-run as is queues a run");

    db.park_work_item_as_actor(&design, true, Some("parked for test"), "human")
        .unwrap();
    let status: String = db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM work_executions WHERE id = ?1", [&rerun], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(status, "cancelled", "parking cancels the queued re-run");
    db.park_work_item_as_actor(&design, false, None, "human").unwrap();

    assert!(
        crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "a park-cancelled never-started re-run must still owe a run"
    );
    let replacement = db
        .request_execution(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&design)
                .build(),
        )
        .expect("the owner's answered decision must still mint a run after un-park");
    assert_ne!(replacement.id, rerun);
    assert_eq!(replacement.kind, ExecutionKind::ProjectDesign);
}

#[test]
fn an_abandoned_never_started_rerun_keeps_the_decision_owing_a_run() {
    let (_dir, db, design, execution) = fixture();
    set_status(&db, &execution, "ready");
    db.start_execution_run(&execution, "worker", "session", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    stop(&db, &design, &execution);
    db.reconcile_declared_incomplete_decisions(false).unwrap();
    let card = declared_incomplete_card(&db, &design);
    answer_rerun_as_is(&db, &card).unwrap();
    let rerun = pending_runs(&db, &design).pop().expect("Re-run as is queues a run");

    set_status(&db, &rerun, "abandoned");

    assert!(
        crate::project_plans::bound_pr_owes_a_run(&db.connect().unwrap(), &design).unwrap(),
        "an engine-abandoned never-started re-run must still owe a run"
    );
}

fn is_parked(item: boss_protocol::WorkItem) -> bool {
    match item {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task.is_parked(),
        other => panic!("expected task, got {other:?}"),
    }
}
