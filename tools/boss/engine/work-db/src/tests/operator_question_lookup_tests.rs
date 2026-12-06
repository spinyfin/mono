//! Tests for work-item operator-question lookup across executions, multiple
//! open questions, missing/closed questions, and state agreement with
//! `blocked: awaiting_operator_answer`.

use boss_protocol::{
    CreateExecutionInput, ExecutionKind, ExecutionStatus, OperatorAnswer, OperatorAnswerType, OperatorChoiceOption,
    OperatorQuestion, OperatorQuestionError, OperatorQuestionStatus, ProposalKind, ProposalState, RunDoneOutcome,
    RunDoneProposalPayload, Task, TaskStatus,
};
use rusqlite::params;

use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::{ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb};

fn yes_no_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nTwo behaviors are defensible.\nYes:\nProceed with option A.\nNo:\nKeep option B.\nRecommendation:\nYes.".to_owned(),
    }
}

fn multiple_choice_question(text: &str, resume_label: &str, park_label: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(resume_label),
            OperatorChoiceOption::park(park_label),
        ]),
        explanation: format!(
            "Context:\nExternal system returned a conflict.\n{resume_label}:\nRetry with reconciled state.\n{park_label}:\nPause until external state stabilizes.\nRecommendation:\n{resume_label}."
        ),
    }
}

fn load_task(db: &WorkDb, id: &str) -> Task {
    crate::query_ensure::query_task(&db.connect().unwrap(), id)
        .unwrap()
        .unwrap()
}

fn start_chore_execution(db: &WorkDb, chore_id: &str) -> String {
    let exec = create_ready_chore_execution(db, chore_id.to_owned());
    db.start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    exec.id
}

fn submit_run_done_question(
    db: &WorkDb,
    exec_id: &str,
    chore_id: &str,
    question: &OperatorQuestion,
    background_coordinator: bool,
    key: &str,
) {
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Waiting on a decision".to_owned(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: exec_id,
                work_item_id: chore_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: key,
            },
            ProposalApplyFlags {
                pr_created_proposals_seam: false,
                background_coordinator,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
}

#[test]
fn answer_by_work_item_id_finds_open_question_asked_by_earlier_execution() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // 1. Earlier execution asks a multiple-choice question and ends (`failed`);
    //    a newer execution is recorded on the same item so `runtime.execution_id`
    //    points at the newer execution rather than the asking execution.
    let chore = create_test_chore(&db, product.id.clone(), "Reconcile upstream configuration");
    let earlier_exec = start_chore_execution(&db, &chore.id);
    let q = multiple_choice_question("How should we handle the upstream drift?", "Resume now", "Park item");
    submit_run_done_question(&db, &earlier_exec, &chore.id, &q, false, "earlier-mc-1");
    db.record_worker_awaiting_operator_answer(&earlier_exec, "blocked on choice", &q)
        .unwrap()
        .unwrap();
    let oq_id = db.list_operator_questions(&chore.id).unwrap()[0].question.id.clone();

    let later_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    let runtime = db.get_task_runtime(&chore.id).unwrap();
    assert_eq!(
        runtime.execution_id.as_deref(),
        Some(later_exec.id.as_str()),
        "runtime execution pointer must point at the later execution"
    );

    let outcome = db
        .answer_operator_question(
            &chore.id,
            OperatorAnswer::MultipleChoice {
                value: "Park item".to_owned(),
            },
        )
        .unwrap();
    assert!(!outcome.minted_execution);
    let updated = load_task(&db, &chore.id);
    assert!(updated.parked_at.is_some(), "park choice must park the work item");
    let record = &db.list_operator_questions(&chore.id).unwrap()[0];
    assert_eq!(record.question.id, oq_id);
    assert_eq!(record.question.execution_id, earlier_exec);
    assert_eq!(record.status, OperatorQuestionStatus::Answered);

    // 2. Same scenario with a `Resume` choice: answering by work-item id finds
    //    the earlier execution's question and mints a continuation execution.
    let chore_resume = create_test_chore(&db, product.id, "Resume after earlier question");
    let earlier_resume = start_chore_execution(&db, &chore_resume.id);
    let q_resume = multiple_choice_question("Pick retry strategy", "Retry cleanly", "Hold off");
    submit_run_done_question(
        &db,
        &earlier_resume,
        &chore_resume.id,
        &q_resume,
        false,
        "earlier-mc-resume",
    );
    db.record_worker_awaiting_operator_answer(&earlier_resume, "blocked on strategy", &q_resume)
        .unwrap()
        .unwrap();
    let later_failed = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore_resume.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    assert_eq!(
        db.get_task_runtime(&chore_resume.id).unwrap().execution_id.as_deref(),
        Some(later_failed.id.as_str())
    );

    let resumed = db
        .answer_operator_question(
            &chore_resume.id,
            OperatorAnswer::MultipleChoice {
                value: "Retry cleanly".to_owned(),
            },
        )
        .unwrap();
    assert!(resumed.minted_execution);
    let resumed_task = load_task(&db, &chore_resume.id);
    assert_eq!(resumed_task.status, TaskStatus::Todo);
    assert!(resumed_task.blocked_reason.is_none());
}

#[test]
fn multiple_open_questions_error_clearly_listing_them_while_specific_question_id_succeeds() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // Case 1: An item holds both its own open question in `operator_questions`
    // and an open deduplication link in `operator_question_links` to another
    // item's open question.
    let canonical = create_test_chore(&db, product.id.clone(), "Canonical item");
    let dual = create_test_chore(&db, product.id.clone(), "Item with direct and linked questions");
    let exec_canonical = start_chore_execution(&db, &canonical.id);
    let q_canonical = yes_no_question("Approve shared schema change?");
    submit_run_done_question(&db, &exec_canonical, &canonical.id, &q_canonical, false, "canon-q");
    db.record_worker_awaiting_operator_answer(&exec_canonical, "blocked", &q_canonical)
        .unwrap()
        .unwrap();
    let canonical_qid = db.list_operator_questions(&canonical.id).unwrap()[0]
        .question
        .id
        .clone();

    let exec_dual_1 = start_chore_execution(&db, &dual.id);
    let q_direct = yes_no_question("Keep local migration fallback?");
    submit_run_done_question(&db, &exec_dual_1, &dual.id, &q_direct, false, "dual-direct-q");
    db.record_worker_awaiting_operator_answer(&exec_dual_1, "blocked", &q_direct)
        .unwrap()
        .unwrap();
    let direct_qid = db.list_operator_questions(&dual.id).unwrap()[0].question.id.clone();

    let exec_dual_2 = start_chore_execution(&db, &dual.id);
    {
        let conn = db.connect().unwrap();
        crate::question_dedup::link_to_existing_question(
            &conn,
            &canonical_qid,
            &dual.id,
            &exec_dual_2,
            "prop_dual_link",
            &q_canonical,
        )
        .unwrap();
    }

    let err = db
        .answer_operator_question(&dual.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    let oq_err = err
        .downcast_ref::<OperatorQuestionError>()
        .expect("must return typed OperatorQuestionError");
    match oq_err {
        OperatorQuestionError::Ambiguous {
            work_item_id,
            questions,
        } => {
            assert_eq!(work_item_id, &dual.id);
            let ids: Vec<&str> = questions.iter().map(|q| q.id.as_str()).collect();
            assert_eq!(ids, vec![direct_qid.as_str(), canonical_qid.as_str()]);
        }
        other => panic!("expected OperatorQuestionError::Ambiguous, got {other:?}"),
    }
    let rendered = oq_err.to_string();
    assert!(rendered.contains(&direct_qid), "{rendered}");
    assert!(rendered.contains(&canonical_qid), "{rendered}");
    assert!(rendered.contains("Keep local migration fallback?"), "{rendered}");
    assert!(rendered.contains("Approve shared schema change?"), "{rendered}");

    // Dismissing without `--question` must fail with the same listing.
    let dismiss_err = db
        .dismiss_operator_question_from(&dual.id, None, Some("not sure"), "human", None)
        .unwrap_err();
    assert!(matches!(
        dismiss_err.downcast_ref::<OperatorQuestionError>(),
        Some(OperatorQuestionError::Ambiguous { .. })
    ));

    // Answering by specific question id resolves `direct_qid`, leaving a single
    // open question on `dual` so answering by `&dual.id` now succeeds.
    db.answer_operator_question(&direct_qid, OperatorAnswer::YesNo { value: false })
        .unwrap();
    // Put `dual` back in `blocked: awaiting_operator_answer` for its remaining
    // linked open question and verify answering by `&dual.id` resolves it.
    let dual_after_first = load_task(&db, &dual.id);
    assert_eq!(dual_after_first.status, TaskStatus::Blocked);
    db.answer_operator_question(&dual.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_eq!(
        db.list_operator_questions(&canonical.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );

    // Case 2: Multiple direct `open` rows in `operator_questions` on one item
    // (simulating legacy/unindexed rows across two executions).
    let multi = create_test_chore(&db, product.id, "Item with two direct open questions");
    let exec_a = start_chore_execution(&db, &multi.id);
    let exec_b = start_chore_execution(&db, &multi.id);
    let q_a = yes_no_question("First open question?");
    let q_b = yes_no_question("Second open question?");
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("DROP INDEX IF EXISTS operator_questions_one_open_per_item;")
            .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oq_multi_1', ?1, ?2, 'prop_m1', ?3, 'open', '1000'),
                    ('oq_multi_2', ?1, ?4, 'prop_m2', ?5, 'open', '1001')",
            params![
                multi.id,
                exec_a,
                serde_json::to_string(&q_a).unwrap(),
                exec_b,
                serde_json::to_string(&q_b).unwrap(),
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id = ?1",
            [&multi.id],
        )
        .unwrap();
    }

    let multi_err = db
        .answer_operator_question(&multi.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    let msg = multi_err.to_string();
    assert!(msg.contains("oq_multi_1"), "{msg}");
    assert!(msg.contains("oq_multi_2"), "{msg}");
    assert!(msg.contains(&exec_a), "{msg}");
    assert!(msg.contains(&exec_b), "{msg}");

    // Addressing `oq_multi_1` directly succeeds, and `&multi.id` then resolves `oq_multi_2`.
    db.answer_operator_question("oq_multi_1", OperatorAnswer::YesNo { value: false })
        .unwrap();
    db.answer_operator_question(&multi.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    let statuses: Vec<OperatorQuestionStatus> = db
        .list_operator_questions(&multi.id)
        .unwrap()
        .into_iter()
        .map(|r| r.status)
        .collect();
    assert_eq!(
        statuses,
        vec![OperatorQuestionStatus::Answered, OperatorQuestionStatus::Answered]
    );
}

#[test]
fn no_open_question_returns_not_found_or_closed_conflict() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // 1. Item with no questions at all -> NotFound.
    let empty_chore = create_test_chore(&db, product.id.clone(), "No questions asked");
    let err = db
        .answer_operator_question(&empty_chore.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::NotFound)
    );

    // 2. Item whose only question was withdrawn -> Conflict { state: "withdrawn" }.
    let withdrawn_chore = create_test_chore(&db, product.id, "Withdrawn question");
    let exec = start_chore_execution(&db, &withdrawn_chore.id);
    let q = yes_no_question("Proceed with migration?");
    submit_run_done_question(&db, &exec, &withdrawn_chore.id, &q, false, "withdrawn-q");
    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
        .unwrap()
        .unwrap();
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        crate::pr_flow::withdraw_questions(&tx, &withdrawn_chore.id, "superseded").unwrap();
        tx.commit().unwrap();
    }
    let withdrawn_err = db
        .answer_operator_question(&withdrawn_chore.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    assert_eq!(
        withdrawn_err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::Conflict {
            state: "withdrawn".to_owned(),
            answer: None,
        })
    );
}

#[test]
fn awaiting_operator_answer_state_and_open_question_lookup_agree() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // 1. Execution opens a question in `apply_run_done` and then terminates via
    //    `fail_pane_parked_execution` (driver crash before completion handler):
    //    the item must park in `blocked: awaiting_operator_answer` (not stay
    //    `active`) and `answer_operator_question(&item.id, ...)` must succeed.
    let crash_chore = create_test_chore(&db, product.id.clone(), "Driver crash after run_done question");
    let crash_exec = start_chore_execution(&db, &crash_chore.id);
    let q_crash = yes_no_question("Approve retry after crash?");
    submit_run_done_question(&db, &crash_exec, &crash_chore.id, &q_crash, false, "crash-q");
    db.fail_pane_parked_execution(&crash_exec, "pane exited unexpectedly")
        .unwrap()
        .unwrap();

    let after_crash = load_task(&db, &crash_chore.id);
    assert_eq!(after_crash.status, TaskStatus::Blocked);
    assert_eq!(after_crash.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let crash_answer = db
        .answer_operator_question(&crash_chore.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(crash_answer.minted_execution);

    // 2. Orphan reap after `apply_run_done` opened a question also parks the
    //    item in `blocked: awaiting_operator_answer`.
    let orphan_chore = create_test_chore(&db, product.id.clone(), "Orphan reap after run_done question");
    let orphan_exec = start_chore_execution(&db, &orphan_chore.id);
    let q_orphan = yes_no_question("Approve after orphan reap?");
    submit_run_done_question(&db, &orphan_exec, &orphan_chore.id, &q_orphan, false, "orphan-q");
    db.mark_execution_orphaned(&orphan_exec, "worker disappeared").unwrap();

    let after_orphan = load_task(&db, &orphan_chore.id);
    assert_eq!(after_orphan.status, TaskStatus::Blocked);
    assert_eq!(after_orphan.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    db.answer_operator_question(&orphan_chore.id, OperatorAnswer::YesNo { value: false })
        .unwrap();

    // 3. Drifted row: item displays `blocked: awaiting_operator_answer` while
    //    its question row was left in `pending_gatekeeper`. Answering by
    //    work-item id promotes and answers it so the advertised state and
    //    `answer <item>` agree.
    let drifted = create_test_chore(&db, product.id.clone(), "Drifted pending_gatekeeper row");
    let drifted_exec = start_chore_execution(&db, &drifted.id);
    let q_drifted = yes_no_question("Unstick drifted pending question?");
    submit_run_done_question(&db, &drifted_exec, &drifted.id, &q_drifted, true, "drifted-q");
    db.record_worker_awaiting_operator_answer(&drifted_exec, "blocked", &q_drifted)
        .unwrap()
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
            [&drifted.id],
        )
        .unwrap();
    }
    let drifted_outcome = db
        .answer_operator_question(&drifted.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(drifted_outcome.minted_execution);
    assert_eq!(
        db.list_operator_questions(&drifted.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );

    // 4. Coordinator-raised question with NULL `execution_id` (empty string in
    //    `OperatorQuestionView`) answered by work-item id succeeds cleanly.
    let coord_chore = create_test_chore(&db, product.id, "Coordinator card with no execution");
    let q_coord = yes_no_question("Approve coordinator-raised question?");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oq_coord_null_exec', ?1, NULL, NULL, ?2, 'open', '2000')",
            params![coord_chore.id, serde_json::to_string(&q_coord).unwrap()],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id = ?1",
            [&coord_chore.id],
        )
        .unwrap();
    }
    let coord_outcome = db
        .answer_operator_question(&coord_chore.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(coord_outcome.minted_execution);
    assert_eq!(load_task(&db, &coord_chore.id).status, TaskStatus::Todo);
}
