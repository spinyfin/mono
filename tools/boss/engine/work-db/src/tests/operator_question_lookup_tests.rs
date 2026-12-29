//! Tests for work-item operator-question lookup across executions, multiple
//! open questions, missing/closed questions, and state agreement with
//! `blocked: awaiting_operator_answer`.

use boss_protocol::{
    CreateExecutionInput, ExecutionKind, ExecutionStatus, GatekeeperResolution, OperatorAnswer, OperatorAnswerType,
    OperatorChoiceOption, OperatorQuestion, OperatorQuestionError, OperatorQuestionStatus, TaskStatus,
};
use rusqlite::params;

use super::gatekeeper_routing_tests::{load_task, start_chore_execution, submit_run_done_question};
use crate::test_support::{create_test_chore, create_test_product, open_db};

fn yes_no_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nTwo behaviors are defensible.\nYes:\nProceed with option A.\nNo:\nKeep option B.\nRecommendation:\nYes.".to_owned(),
    }
}

fn create_prerequisite_question(text: &str, name: &str, brief: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::CreatePrerequisiteTask {
            name: name.to_owned(),
            brief: brief.to_owned(),
            file_count_bypass: None,
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        },
        explanation: format!(
            "Context:\nThis work cannot proceed until a separate change lands.\nYes:\nCreate `{name}` and wait for it.\nNo:\nKeep the existing path.\nRecommendation:\nYes."
        ),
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

    let exec_dual_2 = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&dual.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap()
        .id;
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
    assert!(rendered.contains(&exec_dual_1), "{rendered}");
    assert!(rendered.contains(&exec_canonical), "{rendered}");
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
    let dual_after_first = load_task(&db, &dual.id);
    assert_eq!(dual_after_first.status, TaskStatus::Blocked);
    assert_eq!(
        dual_after_first.blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    db.answer_operator_question(&dual.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_eq!(
        db.list_operator_questions(&canonical.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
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

#[test]
fn withdrawn_link_cannot_answer_or_dismiss_canonical_open_question() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let item_a = create_test_chore(&db, product.id.clone(), "Canonical holder");
    let item_b = create_test_chore(&db, product.id, "Detached linked item");

    let exec_a = start_chore_execution(&db, &item_a.id);
    let q = yes_no_question("Approve shared release step?");
    submit_run_done_question(&db, &exec_a, &item_a.id, &q, false, "canon-withdraw-q");
    db.record_worker_awaiting_operator_answer(&exec_a, "blocked", &q)
        .unwrap()
        .unwrap();
    let canonical_qid = db.list_operator_questions(&item_a.id).unwrap()[0].question.id.clone();

    let exec_b = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&item_b.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap()
        .id;
    {
        let conn = db.connect().unwrap();
        crate::question_dedup::link_to_existing_question(&conn, &canonical_qid, &item_b.id, &exec_b, "prop_b_link", &q)
            .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id = ?1",
            [&item_b.id],
        )
        .unwrap();
        // Moving B back to `todo` fires `operator_question_links_task_override`,
        // withdrawing B's link while A's canonical question remains open.
        conn.execute(
            "UPDATE tasks SET status = 'todo', blocked_reason = NULL WHERE id = ?1",
            [&item_b.id],
        )
        .unwrap();
    }

    let answer_err = db
        .answer_operator_question(&item_b.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    assert_eq!(
        answer_err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::Conflict {
            state: "withdrawn".to_owned(),
            answer: None,
        })
    );

    let dismiss_by_qid_err = db
        .dismiss_operator_question_from(&item_b.id, Some(&canonical_qid), Some("stale"), "human", None)
        .unwrap_err();
    assert_eq!(
        dismiss_by_qid_err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::Conflict {
            state: "withdrawn".to_owned(),
            answer: None,
        })
    );

    let dismiss_bare_err = db
        .dismiss_operator_question_from(&item_b.id, None, Some("stale"), "human", None)
        .unwrap_err();
    assert_eq!(
        dismiss_bare_err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::Conflict {
            state: "withdrawn".to_owned(),
            answer: None,
        })
    );

    // A's canonical question and blocked hold must remain untouched.
    let canon_after = &db.list_operator_questions(&item_a.id).unwrap()[0];
    assert_eq!(canon_after.status, OperatorQuestionStatus::Open);
    let task_a = load_task(&db, &item_a.id);
    assert_eq!(task_a.status, TaskStatus::Blocked);
    assert_eq!(task_a.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
}

#[test]
fn progression_answer_preserves_remaining_open_question_hold() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let sibling = create_test_chore(&db, product.id.clone(), "Sibling canonical holder");
    let chore = create_test_chore(&db, product.id, "Item with primary PR and two open questions");

    // Sibling holds a shared open question.
    let sibling_exec = start_chore_execution(&db, &sibling.id);
    let q_shared = yes_no_question("Approve shared dependency upgrade?");
    submit_run_done_question(&db, &sibling_exec, &sibling.id, &q_shared, false, "prog-sibling-q");
    db.record_worker_awaiting_operator_answer(&sibling_exec, "blocked", &q_shared)
        .unwrap()
        .unwrap();
    let shared_qid = db.list_operator_questions(&sibling.id).unwrap()[0].question.id.clone();

    // `chore` has a primary PR awaiting review, a progression-origin open
    // question, AND an open link to `shared_qid`.
    let prog_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    let q_prog = yes_no_question("Re-run CI after rebase?");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks
             SET pr_url = 'https://github.com/spinyfin/mono/pull/9999',
                 status = 'blocked',
                 blocked_reason = 'awaiting_operator_answer',
                 autostart = 0
             WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oq_prog_first', ?1, ?2, 'prop_prog_1', ?3, 'open', '1000')",
            params![chore.id, prog_exec.id, serde_json::to_string(&q_prog).unwrap()],
        )
        .unwrap();
        crate::question_dedup::link_to_existing_question(
            &conn,
            &shared_qid,
            &chore.id,
            &prog_exec.id,
            "prop_prog_link",
            &q_shared,
        )
        .unwrap();
    }

    // Answer the progression-origin question by id.
    db.answer_operator_question("oq_prog_first", OperatorAnswer::YesNo { value: true })
        .unwrap();

    // The task must remain blocked awaiting an answer (not restored to
    // `in_review`), and the second open link must stay open.
    let after = load_task(&db, &chore.id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let link_status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM operator_question_links WHERE work_item_id = ?1 AND canonical_question_id = ?2",
            params![chore.id, shared_qid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(link_status, "open", "sibling open link must not be withdrawn");
}

#[test]
fn stale_card_on_active_item_with_running_execution_does_not_rewrite_status_or_mint() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    let count_executions = |work_item_id: &str| -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
                [work_item_id],
                |row| row.get(0),
            )
            .unwrap()
    };

    let make_active_with_stale_card = |chore_id: &str, question: &OperatorQuestion, key: &str| -> String {
        let earlier = start_chore_execution(&db, chore_id);
        submit_run_done_question(&db, &earlier, chore_id, question, false, key);
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&earlier])
                .unwrap();
        }
        let running = start_chore_execution(&db, chore_id);
        assert_eq!(load_task(&db, chore_id).status, TaskStatus::Active);
        assert_eq!(
            db.list_operator_questions(chore_id).unwrap()[0].status,
            OperatorQuestionStatus::Open
        );
        running
    };

    // 1. Answering with a `Resume` choice leaves the active task active and
    //    mints no second execution.
    let resume_chore = create_test_chore(&db, product.id.clone(), "Active item with stale resume card");
    let q_1 = multiple_choice_question("Proceed with retry?", "Retry now", "Park item");
    make_active_with_stale_card(&resume_chore.id, &q_1, "stale-active-resume");
    let exec_count_before_1 = count_executions(&resume_chore.id);

    let outcome_1 = db
        .answer_operator_question(
            &resume_chore.id,
            OperatorAnswer::MultipleChoice {
                value: "Retry now".to_owned(),
            },
        )
        .unwrap();
    assert!(!outcome_1.minted_execution);
    assert_eq!(load_task(&db, &resume_chore.id).status, TaskStatus::Active);
    assert_eq!(count_executions(&resume_chore.id), exec_count_before_1);
    assert_eq!(
        db.list_operator_questions(&resume_chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );

    // 2. Answering with a `Park` choice refuses while a live execution owns
    //    the item, leaving the card open and the item unparked.
    let park_chore = create_test_chore(&db, product.id.clone(), "Active item with stale park card");
    let q_2 = multiple_choice_question("Pause work?", "Keep going", "Park item");
    let running_2 = make_active_with_stale_card(&park_chore.id, &q_2, "stale-active-park");
    let exec_count_before_2 = count_executions(&park_chore.id);

    let park_err = db
        .answer_operator_question(
            &park_chore.id,
            OperatorAnswer::MultipleChoice {
                value: "Park item".to_owned(),
            },
        )
        .unwrap_err();
    assert_eq!(
        park_err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::LiveExecution {
            execution_id: running_2.clone(),
            status: "running".to_owned(),
        })
    );
    let park_msg = park_err.to_string();
    assert!(
        park_msg.contains("live run") && park_msg.contains(&running_2) && park_msg.contains("stop it"),
        "unexpected live-execution refusal message: {park_msg}"
    );
    assert!(
        park_msg.contains("dismiss the card") && park_msg.contains("item-changing"),
        "unexpected live-execution refusal message: {park_msg}"
    );
    let after_park = load_task(&db, &park_chore.id);
    assert_eq!(after_park.status, TaskStatus::Active);
    assert!(after_park.parked_at.is_none());
    assert_eq!(count_executions(&park_chore.id), exec_count_before_2);
    assert_eq!(
        db.list_operator_questions(&park_chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );

    // 3. Dismissing a stale card leaves the active task active and mints no
    //    second execution.
    let dismiss_chore = create_test_chore(&db, product.id, "Active item with stale dismiss card");
    let q_3 = yes_no_question("Still relevant?");
    make_active_with_stale_card(&dismiss_chore.id, &q_3, "stale-active-dismiss");
    let exec_count_before_3 = count_executions(&dismiss_chore.id);

    db.dismiss_operator_question_from(&dismiss_chore.id, None, Some("superseded"), "human", None)
        .unwrap();
    let after_dismiss = load_task(&db, &dismiss_chore.id);
    assert_eq!(after_dismiss.status, TaskStatus::Active);
    assert!(after_dismiss.blocked_reason.is_none());
    assert_eq!(count_executions(&dismiss_chore.id), exec_count_before_3);
    assert_eq!(
        db.list_operator_questions(&dismiss_chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Dismissed
    );
}

#[test]
fn stale_create_prerequisite_card_on_live_execution_refuses_and_leaves_linked_item_open() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    let canonical = create_test_chore(&db, product.id.clone(), "Active item with stale prerequisite card");
    let earlier = start_chore_execution(&db, &canonical.id);
    let q = create_prerequisite_question(
        "Create a prerequisite for the sandbox copy?",
        "Copy sandbox.sh onto the Linux build hosts",
        "Install the updated sandbox script on build-1 through build-4.",
    );
    submit_run_done_question(&db, &earlier, &canonical.id, &q, false, "stale-prereq-canonical");
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&earlier])
            .unwrap();
    }
    let running = start_chore_execution(&db, &canonical.id);
    assert_eq!(load_task(&db, &canonical.id).status, TaskStatus::Active);
    let canonical_qid = db.list_operator_questions(&canonical.id).unwrap()[0]
        .question
        .id
        .clone();

    let linked = create_test_chore(&db, product.id, "Blocked item linked to the stale card");
    let linked_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&linked.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
            [&linked.id],
        )
        .unwrap();
        crate::question_dedup::link_to_existing_question(
            &conn,
            &canonical_qid,
            &linked.id,
            &linked_exec.id,
            "prop_stale_prereq_link",
            &q,
        )
        .unwrap();
    }
    let tasks_before: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();

    let err = db
        .answer_operator_question(&canonical.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::LiveExecution {
            execution_id: running,
            status: "running".to_owned(),
        })
    );

    assert_eq!(
        db.list_operator_questions(&canonical.id).unwrap()[0].status,
        OperatorQuestionStatus::Open
    );
    let link_status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM operator_question_links WHERE work_item_id = ?1 AND canonical_question_id = ?2",
            params![linked.id, canonical_qid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(link_status, "open");
    let linked_after = load_task(&db, &linked.id);
    assert_eq!(linked_after.status, TaskStatus::Blocked);
    assert_eq!(linked_after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let tasks_after: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tasks_after, tasks_before, "no prerequisite item must be created");
    let deps: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_item_dependencies WHERE dependent_id = ?1",
            [&canonical.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(deps, 0);
}

#[test]
fn gatekeeper_dependency_resolution_preserves_earlier_open_card() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let prereq = create_test_chore(&db, product.id.clone(), "Prerequisite chore");
    let chore = create_test_chore(
        &db,
        product.id.clone(),
        "Item with open card and later gatekeeper event",
    );

    // Earlier execution leaves an open card and parks the item at
    // `blocked: awaiting_operator_answer`.
    let earlier_exec = start_chore_execution(&db, &chore.id);
    let q_earlier = yes_no_question("Keep earlier human decision card open?");
    submit_run_done_question(&db, &earlier_exec, &chore.id, &q_earlier, false, "gk-dep-earlier-q");
    db.record_worker_awaiting_operator_answer(&earlier_exec, "blocked", &q_earlier)
        .unwrap()
        .unwrap();
    let earlier_qid = db.list_operator_questions(&chore.id).unwrap()[0].question.id.clone();

    // Later execution queues a `pending_gatekeeper` event while the item
    // remains at `blocked: awaiting_operator_answer`.
    let later_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    let task_now = load_task(&db, &chore.id);
    let event_id = "gk_evt_dep_preserve";
    let spawn_token = "tok_dep_preserve";
    let q_later = yes_no_question("Blocked on prerequisite?");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (
                 id, work_item_id, product_id, execution_id, proposal_id, operator_question_id,
                 trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256,
                 state, coordinator_spawn_token, created_at
             ) VALUES (?1, ?2, ?3, ?4, NULL, 'oq_gk_later', 'operator_question', '{}', ?5, ?6, 'evaluating', ?7, '2000')",
            params![
                event_id,
                chore.id,
                product.id,
                later_exec.id,
                task_now.updated_at,
                crate::gatekeeper::task_description_sha256(&task_now.description),
                spawn_token,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id)
             VALUES ('oq_gk_later', ?1, ?2, NULL, ?3, 'pending_gatekeeper', '2001', ?4)",
            params![chore.id, later_exec.id, serde_json::to_string(&q_later).unwrap(), event_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '2002')",
            params![chore.id, prereq.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_actions (id, gatekeeper_event_id, action_kind, target_id, detail_json, created_at)
             VALUES ('gka_dep_1', ?1, 'add_dependency', ?2, '{}', '2002')",
            params![event_id, chore.id],
        )
        .unwrap();
    }

    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: event_id.to_owned(),
        spawn_token: spawn_token.to_owned(),
    };
    db.resolve_gatekeeper_event(
        &binding,
        "Linked prerequisite dependency",
        boss_protocol::GatekeeperResolution::Answer { answer: None },
    )
    .unwrap();

    // The earlier card must remain open and the task must stay at
    // `blocked: awaiting_operator_answer` rather than being stranded.
    let questions = db.list_operator_questions(&chore.id).unwrap();
    let earlier_after = questions
        .iter()
        .find(|q| q.question.id == earlier_qid)
        .expect("earlier question present");
    assert_eq!(earlier_after.status, OperatorQuestionStatus::Open);
    let after = load_task(&db, &chore.id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
}

#[test]
fn gatekeeper_rebrief_preserves_earlier_open_card() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(
        &db,
        product.id.clone(),
        "Item with open card and later gatekeeper rebrief",
    );

    let earlier_exec = start_chore_execution(&db, &chore.id);
    let q_earlier = yes_no_question("Keep earlier human decision card open after rebrief?");
    submit_run_done_question(&db, &earlier_exec, &chore.id, &q_earlier, false, "gk-rebrief-earlier-q");
    db.record_worker_awaiting_operator_answer(&earlier_exec, "blocked", &q_earlier)
        .unwrap()
        .unwrap();
    let earlier_qid = db.list_operator_questions(&chore.id).unwrap()[0].question.id.clone();

    let later_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    let task_now = load_task(&db, &chore.id);
    let event_id = "gk_evt_rebrief_preserve";
    let spawn_token = "tok_rebrief_preserve";
    let q_later = yes_no_question("Coordinator wants a new brief?");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (
                 id, work_item_id, product_id, execution_id, proposal_id, operator_question_id,
                 trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256,
                 state, coordinator_spawn_token, created_at
             ) VALUES (?1, ?2, ?3, ?4, NULL, 'oq_gk_rebrief', 'operator_question', '{}', ?5, ?6, 'evaluating', ?7, '2000')",
            params![
                event_id,
                chore.id,
                product.id,
                later_exec.id,
                task_now.updated_at,
                crate::gatekeeper::task_description_sha256(&task_now.description),
                spawn_token,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id)
             VALUES ('oq_gk_rebrief', ?1, ?2, NULL, ?3, 'pending_gatekeeper', '2001', ?4)",
            params![chore.id, later_exec.id, serde_json::to_string(&q_later).unwrap(), event_id],
        )
        .unwrap();
    }

    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: event_id.to_owned(),
        spawn_token: spawn_token.to_owned(),
    };
    db.resolve_gatekeeper_event(
        &binding,
        "Rewrote the brief for the next run",
        GatekeeperResolution::ReBrief {
            description: "Revised brief that must not withdraw the earlier open card.".to_owned(),
        },
    )
    .unwrap();

    let questions = db.list_operator_questions(&chore.id).unwrap();
    let earlier_after = questions
        .iter()
        .find(|q| q.question.id == earlier_qid)
        .expect("earlier question present");
    assert_eq!(earlier_after.status, OperatorQuestionStatus::Open);
    let after = load_task(&db, &chore.id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(
        after.description,
        "Revised brief that must not withdraw the earlier open card."
    );
}

#[test]
fn multiple_drifted_pending_gatekeeper_rows_promote_oldest_and_close_event() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Multiple drifted pending rows");
    let exec_1 = start_chore_execution(&db, &chore.id);
    let q_1 = yes_no_question("Oldest drifted pending question?");
    submit_run_done_question(&db, &exec_1, &chore.id, &q_1, true, "drift-multi-1");
    db.record_worker_awaiting_operator_answer(&exec_1, "blocked", &q_1)
        .unwrap()
        .unwrap();
    let oldest_qid = db.list_operator_questions(&chore.id).unwrap()[0].question.id.clone();

    let exec_2 = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap();
    let q_2 = yes_no_question("Newer drifted pending question?");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oq_drift_newer', ?1, ?2, 'prop_drift_2', ?3, 'pending_gatekeeper', '9999999999')",
            params![chore.id, exec_2.id, serde_json::to_string(&q_2).unwrap()],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    }

    // Answering by work-item id promotes and answers the oldest pending row
    // instead of returning an unanswerable Ambiguous error, and closes its
    // gatekeeper event out of `queued`.
    let outcome = db
        .answer_operator_question(&chore.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(outcome.minted_execution);
    let oldest_after = db
        .list_operator_questions(&chore.id)
        .unwrap()
        .into_iter()
        .find(|q| q.question.id == oldest_qid)
        .unwrap();
    assert_eq!(oldest_after.status, OperatorQuestionStatus::Answered);
    let ev_id = oldest_after
        .gatekeeper_event_id
        .as_deref()
        .expect("oldest pending row must carry a gatekeeper event");
    let ev_state: String = db
        .connect()
        .unwrap()
        .query_row("SELECT state FROM gatekeeper_events WHERE id = ?1", [ev_id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(ev_state, "resolved");
    let ev_disposition: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT disposition FROM gatekeeper_events WHERE id = ?1",
            [ev_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ev_disposition, "superseded_by_operator");

    let newer_after = db
        .list_operator_questions(&chore.id)
        .unwrap()
        .into_iter()
        .find(|q| q.question.id == "oq_drift_newer")
        .expect("newer pending row still present");
    assert_eq!(newer_after.status, OperatorQuestionStatus::Open);
    let after = load_task(&db, &chore.id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
}

#[test]
fn answer_while_asking_run_is_still_finalizing_refuses_and_preserves_answer_for_retry() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Chore awaiting finalization");
    let asking_exec = start_chore_execution(&db, &chore.id);
    let q = yes_no_question("Should we proceed with option A?");

    // Window between `apply_run_done` opening the card and `record_worker_awaiting_operator_answer`
    // finalizing the asking execution and parking the task.
    submit_run_done_question(&db, &asking_exec, &chore.id, &q, false, "asking-finalizing-1");
    assert_eq!(load_task(&db, &chore.id).status, TaskStatus::Active);

    let err = db
        .answer_operator_question(&chore.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::LiveExecution {
            execution_id: asking_exec.clone(),
            status: "running".to_owned(),
        })
    );
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Open,
        "card must remain open while asking run is finalizing"
    );

    // Finalize the asking run; it must park cleanly without filing a duplicate
    // fallback worker_question attention or stranding the task active.
    let completion = db
        .record_worker_awaiting_operator_answer(&asking_exec, "blocked on decision", &q)
        .unwrap()
        .unwrap();
    assert!(
        completion.attentions.is_empty(),
        "must not file a fallback attention when the card stayed open"
    );
    let parked = load_task(&db, &chore.id);
    assert_eq!(parked.status, TaskStatus::Blocked);
    assert_eq!(parked.blocked_reason.as_deref(), Some("awaiting_operator_answer"));

    // Retrying the answer after finalization delivers it and resumes the item.
    let outcome = db
        .answer_operator_question(&chore.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(outcome.minted_execution);
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
    assert_eq!(load_task(&db, &chore.id).status, TaskStatus::Todo);
}

#[test]
fn stale_card_with_bound_action_on_live_execution_refuses_without_dropping_action() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Active item with bound set-priority card");
    let original_priority = load_task(&db, &chore.id).priority.clone();
    let target_priority = if original_priority == "high" { "low" } else { "high" };

    let earlier = start_chore_execution(&db, &chore.id);
    let q = yes_no_question(&format!("Raise priority to {target_priority}?"));
    let payload = serde_json::json!({
        "outcome": "blocked",
        "summary": "Waiting on priority decision",
        "question": q,
        "answer_actions": [{
            "answer": "yes",
            "action": {
                "kind": "set_priority",
                "item": chore.id,
                "priority": target_priority,
            }
        }],
    })
    .to_string();
    assert_eq!(boss_protocol::run_done_answer_actions(&payload).unwrap().len(), 1);
    let proposal_id = "prop_stale_bound_action";
    let question_id = "oq_stale_bound_action";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, state, idempotency_key, created_at)
             VALUES (?1, ?2, ?3, 'run_done', ?4, 'applied', 'stale-bound-action-1', '1700000000')",
            params![proposal_id, earlier, chore.id, payload],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'open', '1700000000')",
            params![question_id, chore.id, earlier, proposal_id, serde_json::to_string(&q).unwrap()],
        )
        .unwrap();
        conn.execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&earlier])
            .unwrap();
    }
    let running = start_chore_execution(&db, &chore.id);
    assert_eq!(load_task(&db, &chore.id).status, TaskStatus::Active);

    // Answering `yes` would drop the bound `set_priority` action, so it refuses.
    let err = db
        .answer_operator_question(question_id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::LiveExecution {
            execution_id: running,
            status: "running".to_owned(),
        })
    );
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Open,
        "bound-action card must remain open when refused"
    );
    assert_eq!(
        load_task(&db, &chore.id).priority,
        original_priority,
        "bound set-priority target must remain unchanged"
    );

    // Answering `no` carries no bound action, so it is accepted as a plain resume.
    let no_outcome = db
        .answer_operator_question(question_id, OperatorAnswer::YesNo { value: false })
        .unwrap();
    assert!(!no_outcome.minted_execution);
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
    assert_eq!(load_task(&db, &chore.id).priority, original_priority);
}

#[test]
fn stale_create_prerequisite_card_on_live_execution_allows_plain_decline() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Active item with stale prereq card");
    let earlier = start_chore_execution(&db, &chore.id);
    let q = create_prerequisite_question(
        "Create a prerequisite for the helper?",
        "Extract shared helper",
        "Pull the helper into a shared crate.",
    );
    submit_run_done_question(&db, &earlier, &chore.id, &q, false, "stale-prereq-decline");
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&earlier])
            .unwrap();
    }
    let _running = start_chore_execution(&db, &chore.id);
    let exec_count_before: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
            [&chore.id],
            |row| row.get(0),
        )
        .unwrap();

    let outcome = db
        .answer_operator_question(&chore.id, OperatorAnswer::YesNo { value: false })
        .unwrap();
    assert!(!outcome.minted_execution);
    assert_eq!(load_task(&db, &chore.id).status, TaskStatus::Active);
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
    let exec_count_after: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
            [&chore.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(exec_count_after, exec_count_before);
}

#[test]
fn stale_ci_rerun_on_yes_card_on_live_execution_refuses_yes_when_flag_enabled() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Active item with stale CI rerun card");
    let earlier = start_chore_execution(&db, &chore.id);
    let q = yes_no_question("Re-run the flaky CI job?");
    let ci_rerun = boss_protocol::CiRerunOnYes {
        pr_url: "https://github.com/spinyfin/mono/pull/4319".to_owned(),
        head_sha: "deadbeef".to_owned(),
        job: "bazel-build-test".to_owned(),
        reason: Some("transient remote failure".to_owned()),
    };
    let question_id = "oq_stale_ci_rerun";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, question_json, status, created_at, ci_rerun_json)
             VALUES (?1, ?2, ?3, ?4, 'open', '1700000000', ?5)",
            params![
                question_id,
                chore.id,
                earlier,
                serde_json::to_string(&q).unwrap(),
                serde_json::to_string(&ci_rerun).unwrap(),
            ],
        )
        .unwrap();
        conn.execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&earlier])
            .unwrap();
    }
    let running = start_chore_execution(&db, &chore.id);
    assert_eq!(load_task(&db, &chore.id).status, TaskStatus::Active);

    // With owner_approved_ci_rerun enabled, Yes would trigger a CI rerun and
    // return the item to in_review, so the live-execution guard must refuse.
    let err = db
        .answer_operator_question_with_flags(
            question_id,
            OperatorAnswer::YesNo { value: true },
            &crate::GhPrStateChecker,
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            None,
            crate::AnswerFlags {
                suppress_start: false,
                candidate_decisions: true,
                classified_routing: true,
                owner_approved_ci_rerun: true,
                post_merge_pr_metadata_followup_completion: true,
            },
        )
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<OperatorQuestionError>(),
        Some(&OperatorQuestionError::LiveExecution {
            execution_id: running,
            status: "running".to_owned(),
        })
    );
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Open,
        "ci_rerun_on_yes card must remain open when refused"
    );

    // Answering No carries no CI-rerun action, so it is accepted as a plain resume.
    let no_outcome = db
        .answer_operator_question_with_flags(
            question_id,
            OperatorAnswer::YesNo { value: false },
            &crate::GhPrStateChecker,
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            None,
            crate::AnswerFlags {
                suppress_start: false,
                candidate_decisions: true,
                classified_routing: true,
                owner_approved_ci_rerun: true,
                post_merge_pr_metadata_followup_completion: true,
            },
        )
        .unwrap();
    assert!(!no_outcome.minted_execution);
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
}

#[test]
fn find_open_operator_question_for_answer_returns_none_when_ambiguous() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let canonical = create_test_chore(&db, product.id.clone(), "Canonical item");
    let dual = create_test_chore(&db, product.id, "Item with direct and linked questions");
    let exec_canonical = start_chore_execution(&db, &canonical.id);
    let q_canonical = yes_no_question("Approve shared schema change?");
    submit_run_done_question(&db, &exec_canonical, &canonical.id, &q_canonical, false, "ambig-canon");
    db.record_worker_awaiting_operator_answer(&exec_canonical, "blocked", &q_canonical)
        .unwrap()
        .unwrap();
    let canonical_qid = db.list_operator_questions(&canonical.id).unwrap()[0]
        .question
        .id
        .clone();

    let exec_dual_1 = start_chore_execution(&db, &dual.id);
    let q_direct = yes_no_question("Keep local fallback?");
    submit_run_done_question(&db, &exec_dual_1, &dual.id, &q_direct, false, "ambig-direct");
    db.record_worker_awaiting_operator_answer(&exec_dual_1, "blocked", &q_direct)
        .unwrap()
        .unwrap();

    let exec_dual_2 = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&dual.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Failed)
                .build(),
        )
        .unwrap()
        .id;
    {
        let conn = db.connect().unwrap();
        crate::question_dedup::link_to_existing_question(
            &conn,
            &canonical_qid,
            &dual.id,
            &exec_dual_2,
            "prop_ambig_link",
            &q_canonical,
        )
        .unwrap();
    }

    assert!(
        db.find_open_operator_question_for_answer(&dual.id).unwrap().is_none(),
        "pre-check must return Ok(None) on ambiguity so the write path emits OperatorQuestionError::Ambiguous"
    );
    let err = db
        .answer_operator_question(&dual.id, OperatorAnswer::YesNo { value: true })
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<OperatorQuestionError>(),
        Some(OperatorQuestionError::Ambiguous { questions, .. }) if questions.len() == 2
    ));
}
