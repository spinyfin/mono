//! Creation-time validation and the upgrade repair of stored decision cards.

use super::*;
use boss_protocol::{
    ChoiceDisposition, OperatorAnswer, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion,
    OperatorQuestionStatus,
};

fn open() -> WorkDb {
    crate::test_support::open_with_cached_schema(temp_db_path("operator-disposition")).unwrap()
}

fn card(options: Vec<OperatorChoiceOption>) -> OperatorQuestion {
    OperatorQuestion {
        text: "What now?".into(),
        explanation: "Pick one.".into(),
        answer_type: OperatorAnswerType::multiple_choice(options),
    }
}

/// A chore waiting on a stored card that is rewritten into the shape the
/// engine stored before dispositions existed: `choices` only, no `options`.
fn chore_with_pre_upgrade_card(db: &WorkDb, label: &str, choices: &[&str]) -> (String, String) {
    let (_product, chore, execution) = make_waiting_human_chore(db, label);
    let question = card(
        choices
            .iter()
            .map(|choice| OperatorChoiceOption::resume(*choice))
            .collect(),
    );
    crate::pr_flow::insert_question(&db.connect().unwrap(), &execution, "proposal", &question).unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    let legacy = serde_json::json!({
        "text": "What now?",
        "explanation": "Pick one.",
        "answer_type": {"kind": "multiple_choice", "choices": choices},
    });
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET question_json = ?2 WHERE work_item_id = ?1",
            params![chore, legacy.to_string()],
        )
        .unwrap();
    let id = db.list_operator_questions(&chore).unwrap()[0].question.id.clone();
    (chore, id)
}

fn task_row(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected a task or chore, got {other:?}"),
    }
}

#[test]
fn a_question_from_a_project_level_execution_is_still_accepted() {
    for answer_type in [
        OperatorAnswerType::YesNo,
        OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Gradual"),
            OperatorChoiceOption::resume("All at once"),
        ]),
    ] {
        let question = OperatorQuestion {
            text: "Which way?".into(),
            explanation: "Both fit.".into(),
            answer_type,
        };
        crate::operator_disposition::validate_question_for_creation(None, &question).unwrap();
    }
}

#[test]
fn archive_and_park_options_need_a_task_to_act_on() {
    let question = card(vec![
        OperatorChoiceOption::park("Later"),
        OperatorChoiceOption::resume("Now"),
    ]);
    assert!(crate::operator_disposition::validate_question_for_creation(None, &question).is_err());
}

#[test]
fn engine_reserved_dispositions_are_refused_on_worker_cards() {
    let options = vec![
        OperatorChoiceOption::new("Go", ChoiceDisposition::ForceMerge),
        OperatorChoiceOption::resume("Stay"),
    ];
    assert!(OperatorAnswerType::validate_worker_options(&options).is_err());
    assert!(OperatorAnswerType::validate_options(&options).is_ok());
    assert!("force_merge".parse::<ChoiceDisposition>().is_err());
}

#[test]
fn migration_gives_an_open_pre_upgrade_archive_card_an_archive_option_that_archives() {
    let db = open();
    let (chore, question_id) = chore_with_pre_upgrade_card(&db, "archive", &["Archive this item", "Keep going"]);

    crate::operator_disposition::migrate(&db.connect().unwrap()).unwrap();

    let stored = &db.list_operator_questions(&chore).unwrap()[0];
    assert_eq!(
        stored.question.answer_type.choice_disposition("Archive this item"),
        Some(ChoiceDisposition::Archive)
    );
    assert_eq!(
        stored.question.answer_type.choice_disposition("Keep going"),
        Some(ChoiceDisposition::Resume)
    );
    db.answer_operator_question(
        &question_id,
        OperatorAnswer::MultipleChoice {
            value: "Archive this item".into(),
        },
    )
    .unwrap();
    assert_eq!(task_row(&db, &chore).status, TaskStatus::Archived);
}

#[test]
fn migration_gives_an_open_pre_upgrade_park_card_a_park_option_that_parks() {
    let db = open();
    let (chore, question_id) = chore_with_pre_upgrade_card(&db, "park", &["Park this item", "Keep going"]);

    crate::operator_disposition::migrate(&db.connect().unwrap()).unwrap();

    db.answer_operator_question(
        &question_id,
        OperatorAnswer::MultipleChoice {
            value: "Park this item".into(),
        },
    )
    .unwrap();
    assert!(db.is_parked(&chore).unwrap());
}

#[test]
fn migration_leaves_other_labels_resuming_and_is_idempotent() {
    let db = open();
    let (chore, _) = chore_with_pre_upgrade_card(&db, "other", &["Archive the old logs", "Park"]);
    for _ in 0..2 {
        crate::operator_disposition::migrate(&db.connect().unwrap()).unwrap();
    }
    let stored = &db.list_operator_questions(&chore).unwrap()[0];
    assert_eq!(stored.status, OperatorQuestionStatus::Open);
    for label in ["Archive the old logs", "Park"] {
        assert_eq!(
            stored.question.answer_type.choice_disposition(label),
            Some(ChoiceDisposition::Resume),
            "{label}"
        );
    }
}

#[test]
fn migration_keeps_structured_options_it_did_not_write() {
    let db = open();
    let (_product, chore, execution) = make_waiting_human_chore(&db, "structured");
    let question = card(vec![
        OperatorChoiceOption::park("Wait a week"),
        OperatorChoiceOption::resume("Go"),
    ]);
    crate::pr_flow::insert_question(&db.connect().unwrap(), &execution, "proposal", &question).unwrap();
    crate::operator_disposition::migrate(&db.connect().unwrap()).unwrap();
    let stored = &db.list_operator_questions(&chore).unwrap()[0];
    assert_eq!(stored.question.answer_type, question.answer_type);
}

#[test]
fn owner_choice_executes_only_its_disposition_and_records_the_answer() {
    for (label, disposition) in [
        ("Chore is obsolete, archive it", ChoiceDisposition::Archive),
        ("Wait until next week", ChoiceDisposition::Park),
        ("Keep working", ChoiceDisposition::Resume),
    ] {
        let db = open();
        let (_, chore, execution) = make_waiting_human_chore(&db, label);
        let question = card(vec![
            OperatorChoiceOption::archive("Chore is obsolete, archive it"),
            OperatorChoiceOption::park("Wait until next week"),
            OperatorChoiceOption::resume("Keep working"),
        ]);
        crate::pr_flow::insert_question(&db.connect().unwrap(), &execution, "proposal", &question).unwrap();
        db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
            .unwrap();
        let question_id = db.list_operator_questions(&chore).unwrap()[0].question.id.clone();
        let answer = OperatorAnswer::MultipleChoice { value: label.into() };

        let outcome = db.answer_operator_question(&question_id, answer.clone()).unwrap();

        let task = task_row(&db, &chore);
        assert_eq!(
            task.status == TaskStatus::Archived,
            disposition == ChoiceDisposition::Archive
        );
        assert_eq!(db.is_parked(&chore).unwrap(), disposition == ChoiceDisposition::Park);
        assert_eq!(task.last_status_actor, LAST_STATUS_ACTOR_HUMAN);
        assert!(task.operator_question.is_none());
        let history = db.list_operator_questions(&chore).unwrap();
        assert_eq!(history[0].status, OperatorQuestionStatus::Answered);
        assert_eq!(history[0].answer, Some(answer.clone()));
        assert_eq!(history[0].answered_by.as_deref(), Some(LAST_STATUS_ACTOR_HUMAN));
        if disposition == ChoiceDisposition::Archive {
            assert_eq!(task.archived_reason.as_deref(), Some(label));
            assert!(!outcome.minted_execution);
            assert_eq!(db.list_executions(Some(&chore)).unwrap().len(), 1);
        } else {
            assert!(task.archived_reason.is_none());
            assert!(task.description.contains(label));
        }
        // Delivery retries must neither reopen the card nor repeat its effect.
        db.answer_operator_question(&question_id, answer).unwrap();
        assert_eq!(task_row(&db, &chore).status, task.status);
        assert_eq!(db.is_parked(&chore).unwrap(), disposition == ChoiceDisposition::Park);
    }
}

#[test]
fn answering_remove_dependency_drops_the_edge_and_starts_the_worker() {
    let db = open();
    let (product, chore, execution) = make_waiting_human_chore(&db, "rm-edge");
    let prereq = create_test_chore(&db, product, "Prereq");
    let question = card(vec![
        OperatorChoiceOption::remove_dependency("Remove the wait and start the worker", &prereq.id),
        OperatorChoiceOption::archive("Archive this follow-up"),
    ]);
    crate::pr_flow::insert_question(&db.connect().unwrap(), &execution, "proposal", &question).unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    crate::work_dependencies::insert_edge(
        &db.connect().unwrap(),
        &chore,
        &prereq.id,
        crate::work_dependencies::RELATION_BLOCKS,
        "1",
    )
    .unwrap();
    let question_id = db.list_operator_questions(&chore).unwrap()[0].question.id.clone();

    db.answer_operator_question(
        &question_id,
        OperatorAnswer::MultipleChoice {
            value: "Remove the wait and start the worker".into(),
        },
    )
    .unwrap();

    assert!(
        db.gating_prereqs_for(&chore).unwrap().is_empty(),
        "the answered choice must remove the edge"
    );
    let item = task_row(&db, &chore);
    assert_eq!(item.status, TaskStatus::Todo);
    assert!(item.blocked_reason.is_none());
    assert!(
        db.list_executions(Some(&chore))
            .unwrap()
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "removing the edge must mint a ready worker"
    );
}

#[test]
fn a_done_prerequisite_does_not_gate_dispatch() {
    let db = open();
    let (product, chore, execution) = make_waiting_human_chore(&db, "done-prereq");
    let prereq = create_test_chore(&db, product, "Already done");
    crate::work_dependencies::insert_edge(
        &db.connect().unwrap(),
        &chore,
        &prereq.id,
        crate::work_dependencies::RELATION_BLOCKS,
        "1",
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&prereq.id])
        .unwrap();
    assert!(
        db.gating_prereqs_for(&chore).unwrap().is_empty(),
        "a done prerequisite must not gate"
    );
    let question = card(vec![
        OperatorChoiceOption::resume("Keep going"),
        OperatorChoiceOption::archive("Archive this follow-up"),
    ]);
    crate::pr_flow::insert_question(&db.connect().unwrap(), &execution, "proposal", &question).unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "blocked", &question)
        .unwrap();
    let question_id = db.list_operator_questions(&chore).unwrap()[0].question.id.clone();
    db.answer_operator_question(
        &question_id,
        OperatorAnswer::MultipleChoice {
            value: "Keep going".into(),
        },
    )
    .unwrap();
    assert_eq!(task_row(&db, &chore).status, TaskStatus::Todo);
    assert!(
        db.list_executions(Some(&chore))
            .unwrap()
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready)
    );
}

#[test]
fn engine_generated_owner_text_does_not_instruct_cli_commands() {
    let ids = vec!["exec_1_a".to_owned()];
    let mut texts = vec![
        crate::progression_ladder::QUESTION_TEXT.to_owned(),
        crate::progression_ladder::PARK_IT.to_owned(),
        crate::progression_ladder::ARCHIVE_IT.to_owned(),
        boss_protocol::CONFLICT_MISMATCH_CHOICE_REWRITE.to_owned(),
        boss_protocol::CONFLICT_MISMATCH_CHOICE_FORCE_MERGE.to_owned(),
    ];
    for trip in [crate::ChurnTrip::Window, crate::ChurnTrip::Consecutive] {
        let (title, body) = WorkDb::churn_guard_parked_text("sweep", 3, &ids, "terminal executions", trip);
        texts.extend([title, body]);
        texts.push(WorkDb::deliberate_park_text("sweep", Some((trip, 3, &ids))));
    }
    texts.push(WorkDb::deliberate_park_text("sweep", None));
    for text in texts {
        assert!(
            boss_protocol::contains_boss_cli_instruction(&text).is_none(),
            "engine-authored owner text must not instruct a CLI command: {text}"
        );
    }
    let question = card(vec![
        OperatorChoiceOption::remove_dependency("Remove the wait and start the worker", "task_prereq"),
        OperatorChoiceOption::archive("Archive this follow-up"),
    ]);
    question.validate_no_cli_instructions().unwrap();
}

#[test]
fn engine_generated_question_text_does_not_leak_engine_jargon() {
    for text in [
        crate::QUESTION_TEXT,
        "Review findings would expand this PR's scope. Choose how to handle each finding:",
        "Rewrite PR #12 onto the new base, or force a merge?",
        "Remove the wait on the finished prerequisite and start the worker",
        "Land the wiring for PR 3568 is still waiting on a review of the same pull request",
    ] {
        assert!(
            boss_protocol::contains_engine_jargon(text).is_none(),
            "generated question text must not leak engine jargon: {text}"
        );
    }
}

#[test]
fn engine_drops_archived_edges_breaks_owner_revision_cycle_and_starts_the_worker() {
    let db = open();
    let product = create_test_product(&db);
    let root = create_test_chore(&db, product.id.clone(), "Land the wiring");
    let archived = create_test_chore(&db, product.id.clone(), "Archived split");
    let done = create_test_chore(&db, product.id.clone(), "Finished split");
    let followup = create_test_chore(&db, product.id.clone(), "Post-merge review findings");
    let revision = create_test_chore(&db, product.id.clone(), "Review revision");
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/o/r/pull/3568' WHERE id = ?1",
        [&root.id],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&archived.id])
        .unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&done.id])
        .unwrap();
    let root_short: i64 = conn
        .query_row("SELECT short_id FROM tasks WHERE id = ?1", [&root.id], |row| row.get(0))
        .unwrap();
    conn.execute(
        "UPDATE tasks SET kind = 'followup', origin_task_short_id = ?2, origin_pr_number = 3568,
         autostart = 1, status = 'todo' WHERE id = ?1",
        rusqlite::params![followup.id, root_short],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
        rusqlite::params![revision.id, root.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
         VALUES (?1, ?2, 'blocks', '1'), (?1, ?3, 'blocks', '1'), (?1, ?4, 'blocks', '1'), (?4, ?1, 'blocks', '1')",
        rusqlite::params![followup.id, archived.id, done.id, revision.id],
    )
    .unwrap();
    crate::work_dependencies::cycle::rebuild_members(&conn).unwrap();
    drop(conn);
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(followup.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::WaitingDependency)
            .build(),
    )
    .unwrap();

    db.promote_todo_autostart_stuck_executions().unwrap();

    let conn = db.connect().unwrap();
    assert!(
        crate::work_dependencies::query_edge(
            &conn,
            &followup.id,
            &archived.id,
            crate::work_dependencies::RELATION_BLOCKS
        )
        .unwrap()
        .is_none(),
        "archived prerequisite edge must be dropped"
    );
    assert!(
        crate::work_dependencies::query_edge(&conn, &followup.id, &done.id, crate::work_dependencies::RELATION_BLOCKS)
            .unwrap()
            .is_none(),
        "done prerequisite edge must be dropped"
    );
    assert!(
        crate::work_dependencies::query_edge(
            &conn,
            &followup.id,
            &revision.id,
            crate::work_dependencies::RELATION_BLOCKS
        )
        .unwrap()
        .is_none(),
        "follow-up must not wait on a review of its own pull request"
    );
    assert!(
        crate::work_dependencies::query_edge(
            &conn,
            &revision.id,
            &followup.id,
            crate::work_dependencies::RELATION_BLOCKS
        )
        .unwrap()
        .is_none(),
        "review must not wait on the follow-up of the same pull request"
    );
    assert!(
        !crate::work_dependencies::cycle::any_member(&conn, &[&followup.id, &revision.id, &root.id]).unwrap(),
        "owner-revision cycle must be gone"
    );
    drop(conn);
    assert!(
        db.gating_prereqs_for(&followup.id).unwrap().is_empty(),
        "repaired follow-up must not stay gated"
    );
    assert!(
        db.list_executions(Some(&followup.id))
            .unwrap()
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "stale wait must become a ready worker"
    );
}

#[test]
fn engine_cancels_a_stale_waiting_execution_when_the_card_will_not_autostart() {
    let db = open();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "Manual follow-up");
    let archived = create_test_chore(&db, product.id.clone(), "Archived wait");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&archived.id])
        .unwrap();
    crate::work_dependencies::insert_edge(
        &db.connect().unwrap(),
        &chore.id,
        &archived.id,
        crate::work_dependencies::RELATION_BLOCKS,
        "1",
    )
    .unwrap();
    let waiting = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();

    db.promote_todo_autostart_stuck_executions().unwrap();

    assert!(
        crate::work_dependencies::query_edge(
            &db.connect().unwrap(),
            &chore.id,
            &archived.id,
            crate::work_dependencies::RELATION_BLOCKS
        )
        .unwrap()
        .is_some(),
        "an ordinary finished wait stays on disk so a later regression can re-gate"
    );
    assert!(
        db.gating_prereqs_for(&chore.id).unwrap().is_empty(),
        "an archived prerequisite must not keep gating dispatch"
    );
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    let latest = executions.iter().find(|execution| execution.id == waiting.id).unwrap();
    assert_eq!(
        latest.status,
        ExecutionStatus::Cancelled,
        "leftover wait on a card that will not auto-start must be cancelled"
    );
    assert!(
        !executions
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "a manual-start card must not mint a ready worker"
    );
}

/// A parked autostart card that still holds a leftover wait must keep that
/// wait when its prerequisite finishes. Parking owns the occupancy; the
/// leftover-wait sweep must not cancel it, and un-park plus the stuck-wait
/// sweep must promote a worker.
#[test]
fn engine_keeps_a_parked_items_leftover_wait_until_unpark() {
    let db = open();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Parked follow-up");
    let prereq = create_test_chore(&db, product.id.clone(), "Finished wait");
    crate::work_dependencies::insert_edge(
        &db.connect().unwrap(),
        &chore.id,
        &prereq.id,
        crate::work_dependencies::RELATION_BLOCKS,
        "1",
    )
    .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::WaitingDependency)
            .build(),
    )
    .unwrap();
    db.park_work_item_as_actor(&chore.id, true, Some("not now"), "human")
        .unwrap();
    // Direct park cancels never-started occupancy; re-plant the leftover wait
    // so the sweep sees the parked row in the same state a leftover
    // `waiting_dependency` occupancy would have when the prerequisite finishes.
    let waiting = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&prereq.id])
        .unwrap();

    db.promote_todo_autostart_stuck_executions().unwrap();

    assert!(
        db.is_parked(&chore.id).unwrap(),
        "the card stays parked through the sweep"
    );
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    let leftover = executions.iter().find(|execution| execution.id == waiting.id).unwrap();
    assert_eq!(
        leftover.status,
        ExecutionStatus::WaitingDependency,
        "leftover wait on a parked card must not be cancelled"
    );
    assert!(
        !executions
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "a parked card must not mint a ready worker"
    );

    db.park_work_item_as_actor(&chore.id, false, None, "human").unwrap();
    db.promote_todo_autostart_stuck_executions().unwrap();

    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert!(
        executions
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "un-park plus the stuck-wait sweep must promote a worker"
    );
}

struct Asked {
    product: String,
    chore: String,
    execution: String,
}

/// Open a card on a waiting chore, built from the chore's own id so options can
/// name targets, and return the asked state plus the card id.
fn ask(db: &WorkDb, label: &str, options: impl FnOnce(&Asked) -> Vec<OperatorChoiceOption>) -> (Asked, String) {
    let (product, chore, execution) = make_waiting_human_chore(db, label);
    let asked = Asked {
        product,
        chore,
        execution,
    };
    let question = card(options(&asked));
    crate::pr_flow::insert_question(&db.connect().unwrap(), &asked.execution, "proposal", &question).unwrap();
    db.record_worker_awaiting_operator_answer(&asked.execution, "blocked", &question)
        .unwrap();
    let id = db.list_operator_questions(&asked.chore).unwrap()[0].question.id.clone();
    (asked, id)
}

fn choose(db: &WorkDb, question_id: &str, value: &str) -> Result<()> {
    db.answer_operator_question(question_id, OperatorAnswer::MultipleChoice { value: value.into() })
        .map(|_| ())
}

fn make_chain_revision(db: &WorkDb, product: &str, parent: &str, name: &str) -> String {
    let revision = create_test_chore(db, product.to_owned(), name);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
            params![revision.id, parent],
        )
        .unwrap();
    revision.id
}

#[test]
fn answering_restart_clears_dispatch_failure_stamps_and_starts_the_worker() {
    let db = open();
    let (asked, question_id) = ask(&db, "restart", |_| {
        vec![
            OperatorChoiceOption::new("Start it again", ChoiceDisposition::Restart),
            OperatorChoiceOption::archive("Archive this follow-up"),
        ]
    });
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET dispatch_failed_reason = 'churn_guard', dispatch_failed_error = 'boom',
             dispatch_failed_at = '1' WHERE id = ?1",
            [&asked.chore],
        )
        .unwrap();
    choose(&db, &question_id, "Start it again").unwrap();
    let item = task_row(&db, &asked.chore);
    assert_eq!(item.status, TaskStatus::Todo);
    assert!(item.dispatch_failed_reason.is_none());
    assert!(
        db.list_executions(Some(&asked.chore))
            .unwrap()
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready),
        "restart must mint a ready worker"
    );
}

#[test]
fn answering_remove_dependency_with_no_matching_edge_fails_and_keeps_the_card_open() {
    let db = open();
    let (product, _, _) = make_waiting_human_chore(&db, "rm-missing-seed");
    let prereq = create_test_chore(&db, product, "Not a prerequisite");
    let (asked, question_id) = ask(&db, "rm-missing", |_| {
        vec![
            OperatorChoiceOption::remove_dependency("Remove the wait", &prereq.id),
            OperatorChoiceOption::archive("Archive this follow-up"),
        ]
    });
    assert!(choose(&db, &question_id, "Remove the wait").is_err());
    let stored = &db.list_operator_questions(&asked.chore).unwrap()[0];
    assert_eq!(stored.status, OperatorQuestionStatus::Open);
}

#[test]
fn answering_archive_revision_archives_only_an_idle_revision_of_the_same_chain() {
    let db = open();
    let (asked, question_id) = ask(&db, "arch-rev", |asked| {
        let own = make_chain_revision(&db, &asked.product, &asked.chore, "Same chain");
        let other_root = create_test_chore(&db, asked.product.clone(), "Other chain");
        let other = make_chain_revision(&db, &asked.product, &other_root.id, "Other chain revision");
        vec![
            OperatorChoiceOption::archive_revision("Archive the old revision", &own),
            OperatorChoiceOption::archive_revision("Archive the unrelated revision", &other),
            OperatorChoiceOption::resume("Keep going"),
        ]
    });
    assert!(choose(&db, &question_id, "Archive the unrelated revision").is_err());
    let own: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM tasks WHERE kind = 'revision' AND parent_task_id = ?1",
            [&asked.chore],
            |row| row.get(0),
        )
        .unwrap();
    let queued = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(own.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    assert!(
        choose(&db, &question_id, "Archive the old revision").is_err(),
        "a revision with a queued execution must not be archived"
    );
    assert_ne!(task_row(&db, &own).status, TaskStatus::Archived);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'cancelled' WHERE id = ?1",
            [&queued.id],
        )
        .unwrap();
    choose(&db, &question_id, "Archive the old revision").unwrap();
    assert_eq!(task_row(&db, &own).status, TaskStatus::Archived);
}

#[test]
fn answering_retry_ci_on_a_pr_owner_asked_by_progression_returns_it_to_review() {
    let db = open();
    let (asked, question_id) = ask(&db, "retry-ci", |_| {
        vec![
            OperatorChoiceOption::new("Retry CI", ChoiceDisposition::RetryCi),
            OperatorChoiceOption::archive("Archive this follow-up"),
        ]
    });
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/9', ci_attempts_used = 3 WHERE id = ?1",
        [&asked.chore],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
        [&asked.execution],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO task_blocked_signals(work_item_id, reason, created_at) VALUES (?1, 'ci_failure_exhausted', '1')",
        [&asked.chore],
    )
    .unwrap();
    drop(conn);
    choose(&db, &question_id, "Retry CI").unwrap();
    assert_eq!(
        task_row(&db, &asked.chore).status,
        TaskStatus::InReview,
        "a PR owner returns to review"
    );
    let open_signals: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_blocked_signals WHERE work_item_id = ?1 AND reason = 'ci_failure_exhausted'
             AND cleared_at IS NULL",
            [&asked.chore],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(open_signals, 0, "CI exhaustion must be cleared");
}
