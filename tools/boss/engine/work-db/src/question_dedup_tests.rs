use super::*;
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, OperatorAnswer, OperatorAnswerType,
    OperatorChoiceOption, OperatorQuestion, OperatorQuestionStatus,
};

#[test]
fn human_wait_linked_answers_share_one_gate_without_restarting_either_item() {
    let (_dir, db) = open_test_db();
    let product = crate::test_support::create_test_product(&db);
    let parent = create_parent_chore(&db, &product.id, "Rollout", "https://github.com/acme/widget/pull/9");
    let (first, first_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "First rollout step");
    let (second, second_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "Second rollout step");
    let question = OperatorQuestion {
        answer_type: OperatorAnswerType::YesNoWait {
            name: "Confirm the maintenance window".into(),
            brief: "A person confirms that the maintenance window is open.".into(),
        },
        ..yes_no_question("Proceed with the rollout now?")
    };
    for (item, run) in [(&first, &first_run), (&second, &second_run)] {
        crate::pr_flow::insert_question(&db.connect().unwrap(), run, item, &question).unwrap();
        db.record_worker_awaiting_operator_answer(run, "Waiting for confirmation", &question)
            .unwrap();
    }
    assert_eq!(open_question_count(&db), 1);
    assert_eq!(open_link_count(&db), 1);
    let canonical_id = task_row(&db, &first).operator_question.unwrap().id;
    let result = db
        .answer_operator_question(&second, OperatorAnswer::YesNo { value: false })
        .unwrap();
    let gate = result.prerequisite_work_item_id.unwrap();
    assert!(!result.minted_execution);
    assert!(result.dispatch_work_item_id.is_none());
    assert_eq!(open_question_count(&db), 0);
    assert_eq!(open_link_count(&db), 0);
    assert!(task_row(&db, &gate).human_driven);
    assert!(db.latest_execution_for_work_item(&gate).unwrap().is_none());
    for item in [&first, &second] {
        assert_eq!(task_row(&db, item).blocked_reason.as_deref(), Some("dependency"));
        let edges = deps::prerequisites_of(&db.connect().unwrap(), item, Some(RELATION_BLOCKS)).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].prerequisite_id, gate);
        assert!(
            db.latest_execution_for_work_item(item)
                .unwrap()
                .unwrap()
                .status
                .is_terminal()
        );
    }
    assert!(
        !db.answer_operator_question(&canonical_id, OperatorAnswer::YesNo { value: false })
            .unwrap()
            .minted_execution
    );
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM tasks WHERE human_driven = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn prerequisite_identity_and_split_authorizations_do_not_merge_by_name() {
    let link = |id: &str| OperatorQuestion {
        answer_type: OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: None,
            existing_pr: None,
            work_item_id: id.into(),
            name: "Fix CI".into(),
            pr_url: Some("https://github.com/spinyfin/mono/pull/4034".into()),
        },
        ..yes_no_question("Wait for the fix?")
    };
    assert!(!same_blocking_cause(&link("task_a"), &link("task_b")));
    assert!(same_blocking_cause(&link("task_a"), &link("task_a")));
    let create = |id: Option<&str>, count: Option<u32>| OperatorQuestion {
        answer_type: OperatorAnswerType::CreatePrerequisiteTask {
            name: "Fix CI".into(),
            brief: "Repair the build".into(),
            existing_id: id.map(str::to_owned),
            existing_pr: None,
            option_labels: None,
            file_count_bypass: count.map(|files| boss_protocol::FileCountBypassSpec {
                files,
                limit: 30,
                split_clunky_reason: Some("Shared interface".into()),
            }),
        },
        ..yes_no_question("Create the fix?")
    };
    assert!(!same_blocking_cause(
        &create(Some("task_a"), None),
        &create(Some("task_b"), None)
    ));
    assert!(!same_blocking_cause(&create(None, Some(31)), &create(None, Some(35))));
    assert!(!same_blocking_cause(&create(None, Some(31)), &create(None, Some(31))));
}

#[test]
fn explicit_reuse_links_different_words_but_rechecks_scope_and_open_state() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4034");
    let (first, first_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "First");
    let (second, second_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "Second");
    let unrelated = create_parent_chore(
        &db,
        &product.id,
        "Other PR",
        "https://github.com/spinyfin/mono/pull/4035",
    );
    let (other, other_run) = seed_revision_with_exec(&db, &product.id, &unrelated.id, "Other");
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    submit_run_done_proposal(
        &db,
        &first,
        &first_run,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "first",
    );
    db.record_worker_awaiting_operator_answer(&first_run, "blocked", &q)
        .unwrap();
    let related = db.list_related_open_questions(&second).unwrap();
    assert_eq!(related.len(), 1);
    assert!(db.list_related_open_questions(&other).unwrap().is_empty());
    let id = &related[0].question.id;
    let submit = |item: &str, run: &str, key: &str| {
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            work_item_id: item,
            execution_id: run,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: &serde_json::json!({
                "outcome": "blocked", "summary": "Waiting for host setup",
                "question": yes_no_question("Install the required isolation script on our build fleet?"),
                "same_as": id,
            })
            .to_string(),
            idempotency_key: key,
        })
        .unwrap()
        .unwrap()
        .proposal
    };
    assert_eq!(
        submit(&other, &other_run, "wrong-scope").state,
        boss_protocol::ProposalState::Rejected
    );
    assert_eq!(
        submit(&second, &second_run, "reuse").state,
        boss_protocol::ProposalState::Applied
    );
    assert_eq!(open_question_count(&db), 1);
    assert_eq!(open_link_count(&db), 1);
    db.record_worker_awaiting_operator_answer(&second_run, "blocked", &q)
        .unwrap();
    db.answer_operator_question(&first, OperatorAnswer::YesNo { value: true })
        .unwrap();
    let (third, third_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "Third");
    assert_eq!(
        submit(&third, &third_run, "closed").state,
        boss_protocol::ProposalState::Rejected
    );
}

#[test]
fn answered_link_ends_only_its_own_run_cooldown() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4034");
    let (first, first_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "First");
    let (second, second_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "Second");
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    for (item, run) in [(&first, &first_run), (&second, &second_run)] {
        submit_run_done_proposal(
            &db,
            item,
            run,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            run,
        );
        db.record_worker_awaiting_operator_answer(run, "blocked", &q).unwrap();
    }
    let ended = |run: &str| {
        let conn = db.connect().unwrap();
        conn.query_row(
            &format!(
                "SELECT {} FROM tasks t JOIN work_executions e ON e.work_item_id = t.id WHERE e.id = ?1",
                crate::progression_events::run_ended_early_sql("e", "t")
            ),
            [run],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    assert!(!ended(&second_run));
    db.answer_operator_question(&first, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(ended(&second_run));
    assert!(ended(&first_run));
    let another = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&second)
                .kind(ExecutionKind::Progression)
                .build(),
        )
        .unwrap();
    assert!(!ended(&another.id));
}

fn yes_no_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nFour Linux build hosts need the sandbox script.\nYes:\nWork resumes.\nNo:\nWork \
                      stops."
            .to_owned(),
    }
}

fn open_test_db() -> (tempfile::TempDir, WorkDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::test_support::open_with_cached_schema(dir.path().join("work.db")).unwrap();
    (dir, db)
}

#[test]
fn promotion_notifications_upgrade_and_rollback_are_transactional() {
    let (_dir, db) = open_test_db();
    let path = db.path().to_path_buf();
    db.connect()
        .unwrap()
        .execute_batch(
            "DROP TRIGGER question_promotion_insert;
         DROP TRIGGER question_link_repoint;
         DROP TABLE question_promotion_notifications;
         DELETE FROM schema_migrations WHERE id = '20261203_0516_operator_question_promotion_notifications';",
        )
        .unwrap();
    drop(db);
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4034");
    let (first, first_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "First");
    let (second, second_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "Second");
    let q = yes_no_question("Install the host script?");
    for (item, run) in [(&first, &first_run), (&second, &second_run)] {
        submit_run_done_proposal(
            &db,
            item,
            run,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            run,
        );
        db.record_worker_awaiting_operator_answer(run, "blocked", &q).unwrap();
    }
    let mut conn = db.connect().unwrap();
    {
        let tx = conn.transaction().unwrap();
        crate::pr_flow::withdraw_questions(&tx, &first, "test_withdrawal").unwrap();
        assert_eq!(
            drain_promotion_board_events(&tx).unwrap(),
            vec![boss_event_bus::Event::WorkItemChanged {
                product_id: product.id.clone(),
                task_id: second.clone(),
            }]
        );
        tx.rollback().unwrap();
    }
    assert!(drain_promotion_board_events(&conn).unwrap().is_empty());
    drop(conn);
    assert!(task_row(&db, &first).operator_question.is_some());
    assert!(task_row(&db, &second).operator_question.is_none());
}

fn create_parent_chore(db: &WorkDb, product_id: &str, name: &str, pr_url: &str) -> Task {
    let task = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(name)
                .description("Parent chore")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![task.id, pr_url])
        .unwrap();
    task_row(db, &task.id)
}

fn seed_revision_with_exec(db: &WorkDb, product_id: &str, parent_id: &str, name: &str) -> (String, String) {
    let rev = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(name)
                .description("Repair CI on the experiment PR")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
            params![rev.id, parent_id],
        )
        .unwrap();
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(rev.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            params![exec.id],
        )
        .unwrap();
    (rev.id, exec.id)
}

fn task_row(db: &WorkDb, id: &str) -> Task {
    query_task(&db.connect().unwrap(), id).unwrap().unwrap()
}

fn open_question_count(db: &WorkDb) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM operator_questions WHERE status = 'open'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn open_link_count(db: &WorkDb) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM operator_question_links WHERE status = 'open'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn dedup_links_second_revision_on_same_parent_and_answering_one_resolves_both() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(
        &db,
        &product.id,
        "Experiment PR",
        "https://github.com/spinyfin/mono/pull/4034",
    );
    let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "CI repair 1");
    let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "CI repair 2");

    let q1 = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    let q2 = yes_no_question("Copy sandbox.sh to four Linux build hosts?");

    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q1).unwrap();
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q1)
        .unwrap();
    assert_eq!(open_question_count(&db), 1);
    assert_eq!(open_link_count(&db), 0);

    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q2).unwrap();
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q2)
        .unwrap();
    assert_eq!(
        open_question_count(&db),
        1,
        "second revision must not open a second question"
    );
    assert_eq!(
        open_link_count(&db),
        1,
        "second revision must link to the existing question"
    );

    let rev1_row = task_row(&db, &rev1);
    let rev2_row = task_row(&db, &rev2);
    assert!(rev1_row.operator_question.is_some());
    assert!(rev2_row.operator_question.is_none());
    assert_eq!(rev1_row.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(rev2_row.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(
        rev2_row
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("CI repair 1")),
        "linked item blocked_detail should point to the canonical item holding the question: {:?}",
        rev2_row.blocked_detail
    );

    let outcome = db
        .answer_operator_question(&rev1, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(outcome.touched_work_item_ids.contains(&rev2));
    assert_eq!(open_question_count(&db), 0);
    assert_eq!(open_link_count(&db), 0);

    let rev1_after = task_row(&db, &rev1);
    let rev2_after = task_row(&db, &rev2);
    assert_ne!(rev1_after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_ne!(rev2_after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(rev1_after.description.contains("Repo owner approval"));
    assert!(rev2_after.description.contains("Repo owner approval"));
}

#[test]
fn answering_via_linked_item_id_resolves_both() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(
        &db,
        &product.id,
        "Experiment PR",
        "https://github.com/spinyfin/mono/pull/4034",
    );
    let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");

    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q).unwrap();
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
        .unwrap();
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q).unwrap();
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
        .unwrap();

    let outcome = db
        .answer_operator_question(&rev2, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(outcome.touched_work_item_ids.contains(&rev2));
    assert_eq!(
        db.list_operator_questions(&rev1).unwrap()[0].status,
        OperatorQuestionStatus::Answered
    );
    assert_ne!(
        task_row(&db, &rev2).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}

#[test]
fn dedup_does_not_merge_different_causes_or_different_prs() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent1 = create_parent_chore(
        &db,
        &product.id,
        "PR 4034",
        "https://github.com/spinyfin/mono/pull/4034",
    );
    let parent2 = create_parent_chore(
        &db,
        &product.id,
        "PR 4035",
        "https://github.com/spinyfin/mono/pull/4035",
    );
    let (_rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent1.id, "Rev 1");
    let (_rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent1.id, "Rev 2");
    let (_rev3, exec3) = seed_revision_with_exec(&db, &product.id, &parent2.id, "Rev 3");

    let q1 = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    let q_diff = yes_no_question("Drop the legacy CI configuration file?");

    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q1).unwrap();
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q1)
        .unwrap();

    // Different blocking cause on the same parent -> separate question.
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q_diff).unwrap();
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q_diff)
        .unwrap();

    // Same blocking cause on a different PR/parent -> separate question.
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec3, "prop_3", &q1).unwrap();
    db.record_worker_awaiting_operator_answer(&exec3, "blocked", &q1)
        .unwrap();

    assert_eq!(open_question_count(&db), 3);
    assert_eq!(open_link_count(&db), 0);
}

#[test]
fn dismissing_canonical_question_dismisses_linked_item() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(
        &db,
        &product.id,
        "Experiment PR",
        "https://github.com/spinyfin/mono/pull/4034",
    );
    let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");

    let q = OperatorQuestion {
        text: "Copy sandbox.sh onto the four Linux build hosts or park?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Copy and resume"),
            OperatorChoiceOption::park("Park it"),
        ]),
        explanation: "Context:\nChoose one.".into(),
    };
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q).unwrap();
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
        .unwrap();
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q).unwrap();
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
        .unwrap();

    db.dismiss_operator_question_from(&rev1, None, Some("Handled separately"), "human", None)
        .unwrap();
    assert_eq!(open_question_count(&db), 0);
    assert_eq!(open_link_count(&db), 0);
    assert_eq!(
        task_row(&db, &rev1).blocked_reason.as_deref(),
        Some("question_dismissed")
    );
    assert_eq!(
        task_row(&db, &rev2).blocked_reason.as_deref(),
        Some("question_dismissed")
    );
}

#[test]
fn dedup_rejects_different_filenames_hosts_and_dispositions() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(
        &db,
        &product.id,
        "Experiment PR",
        "https://github.com/spinyfin/mono/pull/4034",
    );

    // Different filenames on identical phrasing must not merge.
    let (_r1, e1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (_r2, e2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
    let q_sandbox = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    let q_cleanup = yes_no_question("Copy cleanup.sh onto the four Linux build hosts?");
    crate::pr_flow::insert_question(&db.connect().unwrap(), &e1, "prop_1", &q_sandbox).unwrap();
    db.record_worker_awaiting_operator_answer(&e1, "blocked", &q_sandbox)
        .unwrap();
    crate::pr_flow::insert_question(&db.connect().unwrap(), &e2, "prop_2", &q_cleanup).unwrap();
    db.record_worker_awaiting_operator_answer(&e2, "blocked", &q_cleanup)
        .unwrap();
    assert_eq!(open_question_count(&db), 2);
    assert_eq!(open_link_count(&db), 0);

    // Different host names must not merge.
    let (_r3, e3) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 3");
    let (_r4, e4) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 4");
    let q_hosts_a = yes_no_question("Copy sandbox.sh onto build-host-1 and build-host-2?");
    let q_hosts_b = yes_no_question("Copy sandbox.sh onto build-host-3 and build-host-4?");
    crate::pr_flow::insert_question(&db.connect().unwrap(), &e3, "prop_3", &q_hosts_a).unwrap();
    db.record_worker_awaiting_operator_answer(&e3, "blocked", &q_hosts_a)
        .unwrap();
    crate::pr_flow::insert_question(&db.connect().unwrap(), &e4, "prop_4", &q_hosts_b).unwrap();
    db.record_worker_awaiting_operator_answer(&e4, "blocked", &q_hosts_b)
        .unwrap();
    assert_eq!(open_question_count(&db), 4);
    assert_eq!(open_link_count(&db), 0);

    // Identical MultipleChoice labels with different dispositions must not merge.
    let (_r5, e5) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 5");
    let (_r6, e6) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 6");
    let mc_park = OperatorQuestion {
        text: "How should we handle the failing build host check?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Retry now"),
            OperatorChoiceOption::park("Hold off"),
        ]),
        explanation: "Context:\nChoose.".into(),
    };
    let mc_archive = OperatorQuestion {
        text: "How should we handle the failing build host check?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Retry now"),
            OperatorChoiceOption::archive("Hold off"),
        ]),
        explanation: "Context:\nChoose.".into(),
    };
    crate::pr_flow::insert_question(&db.connect().unwrap(), &e5, "prop_5", &mc_park).unwrap();
    db.record_worker_awaiting_operator_answer(&e5, "blocked", &mc_park)
        .unwrap();
    crate::pr_flow::insert_question(&db.connect().unwrap(), &e6, "prop_6", &mc_archive).unwrap();
    db.record_worker_awaiting_operator_answer(&e6, "blocked", &mc_archive)
        .unwrap();
    assert_eq!(open_question_count(&db), 6);
    assert_eq!(open_link_count(&db), 0);
}

#[test]
fn swapped_source_and_destination_are_not_the_same_cause() {
    assert!(!same_question_text_cause(
        "Copy sandbox.sh from build-1 to build-2?",
        "Copy sandbox.sh from build-2 to build-1?",
    ));
    assert!(!same_question_text_cause("Merge A into B?", "Merge B into A?"));
    assert!(same_question_text_cause(
        "Copy sandbox.sh onto the four Linux build hosts?",
        "Copy sandbox.sh to four Linux build hosts?",
    ));
}

#[test]
fn dedup_does_not_merge_swapped_source_and_destination() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(
        &db,
        &product.id,
        "Experiment PR",
        "https://github.com/spinyfin/mono/pull/4034",
    );
    let (_rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Copy A to B");
    let (_rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Copy B to A");

    let q_forward = yes_no_question("Copy sandbox.sh from build-1 to build-2?");
    let q_reverse = yes_no_question("Copy sandbox.sh from build-2 to build-1?");
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec1, "prop_1", &q_forward).unwrap();
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q_forward)
        .unwrap();
    crate::pr_flow::insert_question(&db.connect().unwrap(), &exec2, "prop_2", &q_reverse).unwrap();
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q_reverse)
        .unwrap();

    assert_eq!(
        open_question_count(&db),
        2,
        "reversed copy direction must open a second question"
    );
    assert_eq!(open_link_count(&db), 0);
}

fn submit_run_done_proposal(
    db: &WorkDb,
    work_item_id: &str,
    execution_id: &str,
    outcome: boss_protocol::RunDoneOutcome,
    question: Option<OperatorQuestion>,
    key: &str,
) {
    let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome,
        summary: "Blocked on host setup.".into(),
        question,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    let res = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: key,
        })
        .unwrap()
        .unwrap_or_else(|e| panic!("proposal rejected: {e:?}"));
    assert_eq!(
        res.proposal.state,
        boss_protocol::ProposalState::Applied,
        "{:?}",
        res.proposal.decision_reason
    );
}

#[tokio::test]
async fn proposal_apply_path_dedups_and_canonical_archive_promotes_and_repoints() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(
        &db,
        &product.id,
        "Experiment PR",
        "https://github.com/spinyfin/mono/pull/4034",
    );
    let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
    let (rev3, exec3) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 3");
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

    submit_run_done_proposal(
        &db,
        &rev1,
        &exec1,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "d1",
    );
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
        .unwrap();
    submit_run_done_proposal(
        &db,
        &rev2,
        &exec2,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "d2",
    );
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
        .unwrap();
    submit_run_done_proposal(
        &db,
        &rev3,
        &exec3,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "d3",
    );
    db.record_worker_awaiting_operator_answer(&exec3, "blocked", &q)
        .unwrap();

    assert_eq!(open_question_count(&db), 1);
    assert_eq!(open_link_count(&db), 2);

    let mut events = db.event_bus().subscribe(boss_event_bus::TopicFilter::all());
    // Archive canonical item -> rev2 is promoted, rev3 is re-pointed to rev2.
    db.update_task(
        &rev1,
        WorkItemPatch::builder()
            .status("archived")
            .archived_reason("no longer needed")
            .build(),
        "human",
    )
    .unwrap();

    assert_eq!(open_question_count(&db), 1);
    assert_eq!(open_link_count(&db), 1);
    let rev2_row = task_row(&db, &rev2);
    let rev3_row = task_row(&db, &rev3);
    assert!(
        rev2_row.operator_question.is_some(),
        "rev2 must be promoted to own an open question"
    );
    assert_eq!(rev2_row.blocked_detail.as_deref(), Some(q.text.as_str()));
    assert!(rev3_row.operator_question.is_none());
    assert!(
        rev3_row.blocked_detail.as_deref().is_some_and(|d| d.contains("Rev 2")),
        "rev3 blocked_detail must re-point to promoted rev2: {:?}",
        rev3_row.blocked_detail
    );

    let mut changed = HashSet::new();
    while !changed.contains(&rev2) || !changed.contains(&rev3) {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("promotion and re-pointing must publish board invalidations")
            .unwrap();
        if let boss_event_bus::Event::WorkItemChanged { task_id, .. } = event {
            changed.insert(task_id);
        }
    }

    // Answering rev2 resolves both rev2 and rev3.
    let outcome = db
        .answer_operator_question(&rev2, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(outcome.touched_work_item_ids.contains(&rev3));
    assert_eq!(open_question_count(&db), 0);
    assert_eq!(open_link_count(&db), 0);
    assert_ne!(
        task_row(&db, &rev2).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    assert_ne!(
        task_row(&db, &rev3).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}

#[test]
fn canonical_status_edit_and_run_done_redeclare_and_withdraw_promote_linked_item() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

    // 1. Canonical status-edited back to todo.
    let p1 = create_parent_chore(&db, &product.id, "PR 1", "https://github.com/spinyfin/mono/pull/4101");
    let (r1a, e1a) = seed_revision_with_exec(&db, &product.id, &p1.id, "R1a");
    let (r1b, e1b) = seed_revision_with_exec(&db, &product.id, &p1.id, "R1b");
    submit_run_done_proposal(
        &db,
        &r1a,
        &e1a,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "k1a",
    );
    db.record_worker_awaiting_operator_answer(&e1a, "blocked", &q).unwrap();
    submit_run_done_proposal(
        &db,
        &r1b,
        &e1b,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "k1b",
    );
    db.record_worker_awaiting_operator_answer(&e1b, "blocked", &q).unwrap();
    db.update_task(&r1a, WorkItemPatch::builder().status("todo").build(), "human")
        .unwrap();
    assert!(task_row(&db, &r1b).operator_question.is_some());
    db.answer_operator_question(&r1b, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_ne!(
        task_row(&db, &r1b).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );

    // 2. Canonical run_done re-declared (superseding canonical question).
    let p2 = create_parent_chore(&db, &product.id, "PR 2", "https://github.com/spinyfin/mono/pull/4102");
    let (r2a, e2a) = seed_revision_with_exec(&db, &product.id, &p2.id, "R2a");
    let (r2b, e2b) = seed_revision_with_exec(&db, &product.id, &p2.id, "R2b");
    submit_run_done_proposal(
        &db,
        &r2a,
        &e2a,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "k2a",
    );
    submit_run_done_proposal(
        &db,
        &r2b,
        &e2b,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "k2b",
    );
    db.record_worker_awaiting_operator_answer(&e2b, "blocked", &q).unwrap();
    // Re-declare canonical execution as delivered without a question.
    submit_run_done_proposal(&db, &r2a, &e2a, boss_protocol::RunDoneOutcome::Delivered, None, "k2a-2");
    assert!(task_row(&db, &r2b).operator_question.is_some());
    db.answer_operator_question(&r2b, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_ne!(
        task_row(&db, &r2b).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );

    // 3. Canonical withdrawn through pr_flow::withdraw_questions.
    let p3 = create_parent_chore(&db, &product.id, "PR 3", "https://github.com/spinyfin/mono/pull/4103");
    let (r3a, e3a) = seed_revision_with_exec(&db, &product.id, &p3.id, "R3a");
    let (r3b, e3b) = seed_revision_with_exec(&db, &product.id, &p3.id, "R3b");
    submit_run_done_proposal(
        &db,
        &r3a,
        &e3a,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "k3a",
    );
    db.record_worker_awaiting_operator_answer(&e3a, "blocked", &q).unwrap();
    submit_run_done_proposal(
        &db,
        &r3b,
        &e3b,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "k3b",
    );
    db.record_worker_awaiting_operator_answer(&e3b, "blocked", &q).unwrap();
    crate::pr_flow::withdraw_questions(&db.connect().unwrap(), &r3a, "restarted_without_answer").unwrap();
    assert!(task_row(&db, &r3b).operator_question.is_some());
    db.answer_operator_question(&r3b, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_ne!(
        task_row(&db, &r3b).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}

#[test]
fn linked_run_done_redeclare_withdraws_link_without_affecting_canonical() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4104");
    let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

    submit_run_done_proposal(
        &db,
        &rev1,
        &exec1,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "l1",
    );
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
        .unwrap();
    submit_run_done_proposal(
        &db,
        &rev2,
        &exec2,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "l2",
    );
    assert_eq!(open_question_count(&db), 1);
    assert_eq!(open_link_count(&db), 1);

    submit_run_done_proposal(
        &db,
        &rev2,
        &exec2,
        boss_protocol::RunDoneOutcome::Delivered,
        None,
        "l2-redeclare",
    );
    assert_eq!(open_question_count(&db), 1);
    assert_eq!(open_link_count(&db), 0);
}

#[test]
fn answering_multiple_choice_park_parks_canonical_and_linked_items() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4105");
    let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
    let q = OperatorQuestion {
        text: "Copy sandbox.sh onto the four Linux build hosts or park?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Copy and resume"),
            OperatorChoiceOption::park("Park it"),
        ]),
        explanation: "Context:\nChoose one.".into(),
    };
    submit_run_done_proposal(
        &db,
        &rev1,
        &exec1,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "p1",
    );
    db.record_worker_awaiting_operator_answer(&exec1, "blocked", &q)
        .unwrap();
    submit_run_done_proposal(
        &db,
        &rev2,
        &exec2,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "p2",
    );
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
        .unwrap();

    let outcome = db
        .answer_operator_question(
            &rev1,
            OperatorAnswer::MultipleChoice {
                value: "Park it".into(),
            },
        )
        .unwrap();
    assert!(outcome.touched_work_item_ids.contains(&rev2));
    assert_eq!(open_question_count(&db), 0);
    assert_eq!(open_link_count(&db), 0);
    assert!(task_row(&db, &parent.id).parked_at.is_some());
    assert_ne!(
        task_row(&db, &rev1).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    assert_ne!(
        task_row(&db, &rev2).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
}

#[test]
fn finding_confirmation_questions_on_two_revisions_of_same_pr_stay_separate() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4106");
    let (rev1, exec1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (rev2, exec2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");

    // Seed an owed high-severity rejection on each revision.
    for (rev, fid) in [(&rev1, "F1"), (&rev2, "F2")] {
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO pr_review_finding_dispositions
                 (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence,
                  triggered_confirmation, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'high', 'rejected_premise', 'checked `foo.rs:1`', 1, '1', '1')",
                params![format!("disp_{fid}"), format!("prop_{fid}"), rev, fid],
            )
            .unwrap();
    }

    // Raise engine finding-confirmation decision for both revisions.
    {
        let conn = db.connect().unwrap();
        let q1 = crate::finding_confirmation::raise_engine_decision_in_tx(
            &conn,
            &exec1,
            "engine:finding_confirmation:1",
            None,
        )
        .unwrap();
        assert!(q1.is_some());
        let q2 = crate::finding_confirmation::raise_engine_decision_in_tx(
            &conn,
            &exec2,
            "engine:finding_confirmation:2",
            None,
        )
        .unwrap();
        assert!(q2.is_some());
    }

    assert_eq!(open_question_count(&db), 2, "finding confirmations must not dedup");
    assert_eq!(open_link_count(&db), 0);
    assert!(task_row(&db, &rev1).operator_question.is_some());
    assert!(task_row(&db, &rev2).operator_question.is_some());

    let linked_count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM pr_review_finding_dispositions WHERE confirmation_question_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(linked_count, 2);
}

#[test]
fn progression_questions_with_bound_actions_stay_separate() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4107");
    let (rev1, w1) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 1");
    let (rev2, w2) = seed_revision_with_exec(&db, &product.id, &parent.id, "Rev 2");
    for w in [&w1, &w2] {
        db.connect()
            .unwrap()
            .execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", params![w])
            .unwrap();
    }

    // Create two progression runs (one on rev1, one on rev2) with distinct item-local bound actions.
    let prog1 = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(rev1.clone())
                .kind(ExecutionKind::Progression)
                .build(),
        )
        .unwrap();
    let prog2 = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(rev2.clone())
                .kind(ExecutionKind::Progression)
                .build(),
        )
        .unwrap();
    for prog_id in [&prog1.id, &prog2.id] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                params![prog_id],
            )
            .unwrap();
        db.capture_progression_neighbourhood(prog_id).unwrap();
    }

    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    for (prog_id, rev, key) in [(&prog1.id, &rev1, "ba1"), (&prog2.id, &rev2, "ba2")] {
        let action = boss_protocol::OwnerAction::parse(&format!("set-priority {rev} high")).unwrap();
        let payload = serde_json::json!({
            "outcome": "blocked",
            "summary": "Needs host script and priority bump.",
            "criterion": "1",
            "question": q,
            "answer_actions": [{"answer": "yes", "action": action}]
        })
        .to_string();
        let res = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: prog_id,
                work_item_id: rev,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: key,
            })
            .unwrap()
            .unwrap_or_else(|e| panic!("progression proposal rejected: {e:?}"));
        assert_eq!(
            res.proposal.state,
            boss_protocol::ProposalState::Applied,
            "{:?}",
            res.proposal.decision_reason
        );
        db.finish_progression_declared(prog_id).unwrap();
    }

    assert_eq!(open_question_count(&db), 2);
    assert_eq!(open_link_count(&db), 0);
    assert_eq!(task_row(&db, &rev1).priority, "medium");
    assert_eq!(task_row(&db, &rev2).priority, "medium");

    // A scope recheck would refuse the second card's action. It must not
    // prevent answering the first card or silently execute on that click.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET progression_neighbourhood = '[]' WHERE id = ?1",
            [&prog2.id],
        )
        .unwrap();
    let outcome = db
        .answer_operator_question(&rev1, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(!outcome.touched_work_item_ids.contains(&rev2));
    assert_eq!(
        task_row(&db, &rev1).priority,
        "high",
        "canonical bound action must apply"
    );
    assert_eq!(
        task_row(&db, &rev2).priority,
        "medium",
        "the other card was not answered"
    );
    assert!(
        db.answer_operator_question(&rev2, OperatorAnswer::YesNo { value: true })
            .is_err()
    );
}

#[test]
fn mixed_progression_and_worker_participants_keep_own_restart_paths_in_both_orders() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");

    for progression_first in [true, false] {
        let (parent_name, pr) = if progression_first {
            ("PR prog-first", "https://github.com/spinyfin/mono/pull/4108")
        } else {
            ("PR worker-first", "https://github.com/spinyfin/mono/pull/4109")
        };
        let parent = create_parent_chore(&db, &product.id, parent_name, pr);
        let suffix = if progression_first {
            "prog-first"
        } else {
            "worker-first"
        };
        let (prog_rev, prog_prior_exec) =
            seed_revision_with_exec(&db, &product.id, &parent.id, &format!("Prog Rev {suffix}"));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
                params![prog_prior_exec],
            )
            .unwrap();
        let (worker_rev, worker_exec) =
            seed_revision_with_exec(&db, &product.id, &parent.id, &format!("Worker Rev {suffix}"));

        // Give the worker execution a distinct preferred workspace.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET preferred_workspace_id = 'ws-worker-own' WHERE id = ?1",
                params![worker_exec],
            )
            .unwrap();

        // Put prog_rev in a blocked state before progression parks it on a question.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', autostart = 0 WHERE id = ?1",
                params![prog_rev],
            )
            .unwrap();
        let prog_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(prog_rev.clone())
                    .kind(ExecutionKind::Progression)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                params![prog_exec.id],
            )
            .unwrap();
        db.capture_progression_neighbourhood(&prog_exec.id).unwrap();

        let ask_prog = || {
            let payload = serde_json::json!({
                "outcome": "blocked",
                "summary": "Needs host script.",
                "criterion": "3",
                "question": q,
            })
            .to_string();
            let res = db
                .submit_worker_proposal(SubmitWorkerProposalInput {
                    execution_id: &prog_exec.id,
                    work_item_id: &prog_rev,
                    kind: boss_protocol::ProposalKind::RunDone,
                    payload_json: &payload,
                    idempotency_key: "mix-prog",
                })
                .unwrap()
                .unwrap();
            assert_eq!(res.proposal.state, boss_protocol::ProposalState::Applied);
            db.finish_progression_declared(&prog_exec.id).unwrap();
        };
        let ask_worker = || {
            submit_run_done_proposal(
                &db,
                &worker_rev,
                &worker_exec,
                boss_protocol::RunDoneOutcome::Blocked,
                Some(q.clone()),
                "mix-worker",
            );
            db.record_worker_awaiting_operator_answer(&worker_exec, "blocked", &q)
                .unwrap();
        };

        let canonical_item = if progression_first {
            ask_prog();
            ask_worker();
            &prog_rev
        } else {
            ask_worker();
            ask_prog();
            &worker_rev
        };

        db.answer_operator_question(canonical_item, OperatorAnswer::YesNo { value: true })
            .unwrap();

        // Worker item must take the worker restart path: status = todo, autostart = true,
        // with a newly minted/queued execution inheriting its own preferred_workspace_id.
        let worker_after = task_row(&db, &worker_rev);
        assert_eq!(
            worker_after.status,
            TaskStatus::Todo,
            "worker item must restart to todo (progression_first={progression_first})"
        );
        assert!(worker_after.autostart, "worker item must re-enable autostart");
        let new_exec_ws: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT preferred_workspace_id FROM work_executions
                 WHERE work_item_id = ?1 AND id <> ?2
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                params![worker_rev, worker_exec],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
            .flatten();
        assert_eq!(
            new_exec_ws.as_deref(),
            Some("ws-worker-own"),
            "worker continuation must inherit its own workspace preference (progression_first={progression_first})"
        );

        // Progression item must take the progression restore path (restored to its prior
        // blocked/worker_failed state with autostart = false, NOT worker todo/autostart = true).
        let prog_after = task_row(&db, &prog_rev);
        assert_eq!(
            prog_after.status,
            TaskStatus::Blocked,
            "progression item must restore its prior stuck status (progression_first={progression_first})"
        );
        assert_eq!(prog_after.blocked_reason.as_deref(), Some("worker_failed"));
        assert!(!prog_after.autostart, "progression item must keep autostart=false");
    }
}

#[test]
fn related_listing_omits_questions_the_matcher_refuses() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4034");
    let (first, first_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "First");
    let (second, _second_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "Second");
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    submit_run_done_proposal(
        &db,
        &first,
        &first_run,
        boss_protocol::RunDoneOutcome::Blocked,
        Some(q.clone()),
        "first",
    );
    db.record_worker_awaiting_operator_answer(&first_run, "blocked", &q)
        .unwrap();
    assert_eq!(db.list_related_open_questions(&second).unwrap().len(), 1);
    // The asker's own question is never offered back to it.
    assert!(db.list_related_open_questions(&first).unwrap().is_empty());
    // A candidate whose proposal binds board actions is never shareable.
    {
        let conn = db.connect().unwrap();
        let proposal_id: String = conn
            .query_row("SELECT proposal_id FROM operator_questions", [], |row| row.get(0))
            .unwrap();
        let action = boss_protocol::OwnerAction::parse(&format!("set-priority {first} high")).unwrap();
        let mut payload = super::question_dedup::proposal_payload(&conn, &proposal_id).unwrap();
        payload["answer_actions"] = serde_json::json!([{"answer": "yes", "action": action}]);
        conn.execute(
            "UPDATE worker_proposals SET payload_json = ?2 WHERE id = ?1",
            params![proposal_id, payload.to_string()],
        )
        .unwrap();
    }
    assert!(db.list_related_open_questions(&second).unwrap().is_empty());
}

#[test]
fn legacy_link_with_bound_actions_never_runs_them_when_the_shared_question_is_answered() {
    let (_dir, db) = open_test_db();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let parent = create_parent_chore(&db, &product.id, "PR", "https://github.com/spinyfin/mono/pull/4034");
    let (first, first_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "First");
    let (second, second_run) = seed_revision_with_exec(&db, &product.id, &parent.id, "Second");
    let q = yes_no_question("Copy sandbox.sh onto the four Linux build hosts?");
    for (item, run) in [(&first, &first_run), (&second, &second_run)] {
        submit_run_done_proposal(
            &db,
            item,
            run,
            boss_protocol::RunDoneOutcome::Blocked,
            Some(q.clone()),
            "k",
        );
        db.record_worker_awaiting_operator_answer(run, "blocked", &q).unwrap();
    }
    assert_eq!(open_link_count(&db), 1);
    // Reshape the link as one created before action-bearing proposals were refused.
    let conn = db.connect().unwrap();
    let proposal_id: String = conn
        .query_row("SELECT proposal_id FROM operator_question_links", [], |row| row.get(0))
        .unwrap();
    let action = boss_protocol::OwnerAction::parse(&format!("set-priority {second} high")).unwrap();
    let mut payload = super::question_dedup::proposal_payload(&conn, &proposal_id).unwrap();
    payload["answer_actions"] = serde_json::json!([{"answer": "yes", "action": action}]);
    conn.execute(
        "UPDATE worker_proposals SET payload_json = ?2 WHERE id = ?1",
        params![proposal_id, payload.to_string()],
    )
    .unwrap();
    drop(conn);
    db.answer_operator_question(&first, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_eq!(task_row(&db, &second).priority, "medium");
}
