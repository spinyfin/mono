use super::*;
use crate::test_support::{create_active_chore, create_execution_started_now, create_product, open_db};
use boss_protocol::{ChoiceDisposition, OperatorChoiceOption, TaskStatus};
use rusqlite::params;

const YES_NO_EXPLANATION: &str = "Context:\nChoose whether the blocked work may use the shared environment.\nYes:\nUse the shared environment.\nNo:\nLeave the work blocked.\nRecommendation:\nI recommend Yes because the environment is available.";

const MULTI_EXPLANATION: &str = "Context:\nChoose which environment the blocked work should use.\nStaging:\nUse staging.\nProduction:\nUse production.\nRecommendation:\nI recommend Staging because it is isolated.";

fn yes_no_question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Use the shared environment for the blocked work?".into(),
        explanation: YES_NO_EXPLANATION.into(),
        answer_type: OperatorAnswerType::YesNo,
    }
}

fn multi_question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Which environment should the blocked work use?".into(),
        explanation: MULTI_EXPLANATION.into(),
        answer_type: OperatorAnswerType::MultipleChoice {
            choices: vec!["Staging".into(), "Production".into()],
            options: vec![
                OperatorChoiceOption::new("Staging", ChoiceDisposition::Resume),
                OperatorChoiceOption::new("Production", ChoiceDisposition::Resume),
            ],
            scope_deferral: None,
        },
    }
}

fn intake(origin: &str, key: &str, kind: BlockerKind) -> OriginGapIntake {
    OriginGapIntake::builder()
        .source_key(key)
        .origin_task_id(origin)
        .blocker_kind(kind)
        .summary("Run the migration against staging")
        .reason("Production credentials are unavailable")
        .unblock_condition("A staging credential is available")
        .build()
}

fn recorded(outcome: OriginGapIntakeOutcome) -> OriginGap {
    match outcome {
        OriginGapIntakeOutcome::Recorded(gap) => gap,
        other => panic!("expected new gap, got {other:?}"),
    }
}

fn reload_gap(db: &WorkDb, id: &str) -> OriginGap {
    db.origin_gap(id).unwrap().unwrap()
}

fn open_question_id(gap: &OriginGap) -> String {
    gap.question_id.clone().expect("gap should have a question")
}

fn open_origin_gap_question_count(db: &WorkDb, origin: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM operator_questions
             WHERE work_item_id = ?1 AND status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'",
            [origin],
            |row| row.get(0),
        )
        .unwrap()
}

fn work_counts(db: &WorkDb) -> (i64, i64, i64) {
    let conn = db.connect().unwrap();
    let tasks = conn
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    let candidates = conn
        .query_row("SELECT COUNT(*) FROM candidate_tasks", [], |row| row.get(0))
        .unwrap();
    let executions = conn
        .query_row("SELECT COUNT(*) FROM work_executions", [], |row| row.get(0))
        .unwrap();
    (tasks, candidates, executions)
}

fn insert_worker_question(db: &WorkDb, origin: &str, id: &str) {
    let question = OperatorQuestion {
        text: "Approve expanding this change?".into(),
        explanation: YES_NO_EXPLANATION.into(),
        answer_type: OperatorAnswerType::YesNo,
    };
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at, question_kind)
             VALUES (?1, ?2, ?3, 'open', ?4, 'worker')",
            params![id, origin, serde_json::to_string(&question).unwrap(), now_string()],
        )
        .unwrap();
}

fn insert_candidate_question(db: &WorkDb, origin: &str, id: &str) {
    let question = OperatorQuestion {
        text: "Keep the parser repair candidate?".into(),
        explanation: YES_NO_EXPLANATION.into(),
        answer_type: OperatorAnswerType::YesNo,
    };
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at, question_kind)
             VALUES (?1, ?2, ?3, 'open', ?4, 'candidate_review')",
            params![id, origin, serde_json::to_string(&question).unwrap(), now_string()],
        )
        .unwrap();
}

#[test]
fn recording_a_gap_creates_no_work_candidate_or_execution() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let execution = create_execution_started_now(&db, &origin);
    let conn = db.connect().unwrap();
    let tasks_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    let candidates_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM candidate_tasks", [], |row| row.get(0))
        .unwrap();
    let executions_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM work_executions", [], |row| row.get(0))
        .unwrap();
    drop(conn);

    let mut input = intake(&origin, "deferred-1", BlockerKind::Access);
    input.execution_id = Some(execution.clone());
    input.proposal_id = Some("prop-1".into());
    input.review_finding_id = Some("finding-1".into());
    let gap = recorded(db.record_origin_gap(&input).unwrap());

    assert_eq!(gap.origin_task_id, origin);
    assert_eq!(gap.chain_root_id, origin);
    assert_eq!(gap.execution_id.as_deref(), Some(execution.as_str()));
    assert_eq!(gap.proposal_id.as_deref(), Some("prop-1"));
    assert_eq!(gap.review_finding_id.as_deref(), Some("finding-1"));
    assert_eq!(gap.state, "open");
    assert!(gap.question_id.is_none());

    let conn = db.connect().unwrap();
    let tasks_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    let candidates_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM candidate_tasks", [], |row| row.get(0))
        .unwrap();
    let executions_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM work_executions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tasks_after, tasks_before);
    assert_eq!(candidates_after, candidates_before);
    assert_eq!(executions_after, executions_before);
    drop(conn);

    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert!(origin_task.description.contains(ORIGIN_GAP_MARKER));
    assert!(origin_task.description.contains("kind=access"));
    assert!(origin_task.description.contains("Run the migration against staging"));
    assert_eq!(db.origin_gaps_for_origin(&origin).unwrap().len(), 1);
    assert_eq!(db.origin_gaps_for_chain(&origin).unwrap().len(), 1);
    assert_eq!(
        db.origin_gap_counts_by_blocker_kind(&product).unwrap(),
        vec![OriginGapKindCount {
            blocker_kind: BlockerKind::Access,
            count: 1,
        }]
    );
}

#[test]
fn repeated_intake_is_idempotent_and_does_not_duplicate_history() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let first = recorded(
        db.record_origin_gap(&intake(&origin, "same-key", BlockerKind::Other))
            .unwrap(),
    );
    let mut retry = intake(&origin, "same-key", BlockerKind::Credentials);
    retry.summary = "A different summary".into();
    let second = db.record_origin_gap(&retry).unwrap();
    let OriginGapIntakeOutcome::Existing(existing) = second else {
        panic!("expected existing gap, got {second:?}");
    };
    assert_eq!(existing.id, first.id);
    assert_eq!(existing.summary, first.summary);
    assert_eq!(db.origin_gaps_for_origin(&origin).unwrap().len(), 1);
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_eq!(origin_task.description.matches(ORIGIN_GAP_MARKER).count(), 1);
}

#[test]
fn owner_decision_gaps_require_a_real_structured_decision() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");

    let error = db
        .record_origin_gap(&intake(&origin, "missing-question", BlockerKind::OwnerDecision))
        .unwrap_err();
    assert!(format!("{error:#}").contains("structured decision"));

    let mut with_question = intake(&origin, "wrong-kind", BlockerKind::Access);
    with_question.question = Some(yes_no_question());
    assert!(db.record_origin_gap(&with_question).is_err());

    let mut one_choice = intake(&origin, "one-choice", BlockerKind::OwnerDecision);
    one_choice.question = Some(OperatorQuestion {
        text: "Only one option?".into(),
        explanation: "Context:\nOne.\nOnly:\nOnly option.\nRecommendation:\nOnly.".into(),
        answer_type: OperatorAnswerType::MultipleChoice {
            choices: vec!["Only".into()],
            options: vec![OperatorChoiceOption::new("Only", ChoiceDisposition::Resume)],
            scope_deferral: None,
        },
    });
    assert!(db.record_origin_gap(&one_choice).is_err());
    assert!(db.origin_gaps_for_origin(&origin).unwrap().is_empty());

    let mut valid = intake(&origin, "valid-question", BlockerKind::OwnerDecision);
    valid.question = Some(multi_question());
    let gap = recorded(db.record_origin_gap(&valid).unwrap());
    assert_eq!(gap.state, "open");
    assert!(gap.question_id.is_some());
    assert_eq!(gap.question, Some(multi_question()));
}

#[test]
fn multiple_owner_gaps_keep_one_question_and_promote_pending_without_touching_other_kinds() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    insert_worker_question(&db, &origin, "oq_worker");
    insert_candidate_question(&db, &origin, "oq_candidate");
    let counts_before = work_counts(&db);
    let mut first_input = intake(&origin, "decision-1", BlockerKind::OwnerDecision);
    first_input.question = Some(yes_no_question());
    let first = recorded(db.record_origin_gap(&first_input).unwrap());
    assert_eq!(first.state, "open");

    let mut second_input = intake(&origin, "decision-2", BlockerKind::OwnerDecision);
    second_input.question = Some(multi_question());
    let second = recorded(db.record_origin_gap(&second_input).unwrap());
    assert_eq!(second.state, "pending");
    assert!(second.question_id.is_none());
    let repeated = db.record_origin_gap(&second_input).unwrap();
    assert!(matches!(repeated, OriginGapIntakeOutcome::Existing(_)));
    assert_eq!(open_origin_gap_question_count(&db, &origin), 1);

    let open_ids: Vec<String> = db
        .list_operator_questions(&origin)
        .unwrap()
        .into_iter()
        .filter(|record| record.status == boss_protocol::OperatorQuestionStatus::Open)
        .map(|record| record.question.id)
        .collect();
    assert_eq!(open_ids.len(), 3);
    assert!(open_ids.contains(&"oq_worker".to_owned()));
    assert!(open_ids.contains(&"oq_candidate".to_owned()));
    assert!(open_ids.contains(&open_question_id(&first)));

    let origin_before = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    db.answer_operator_question(&open_question_id(&first), OperatorAnswer::YesNo { value: true })
        .unwrap();

    let first_after = reload_gap(&db, &first.id);
    assert_eq!(first_after.state, "answered");
    assert_eq!(first_after.decision.as_deref(), Some("Yes"));
    assert_eq!(first_after.decided_by.as_deref(), Some("human"));
    assert!(first_after.decision_json.is_some());

    let second_after = reload_gap(&db, &second.id);
    assert_eq!(second_after.state, "open");
    let second_question = open_question_id(&second_after);
    assert_ne!(second_question, open_question_id(&first));
    assert!(db.list_operator_questions(&origin).unwrap().iter().any(
        |record| record.question.id == "oq_worker" && record.status == boss_protocol::OperatorQuestionStatus::Open
    ));
    assert!(
        db.list_operator_questions(&origin)
            .unwrap()
            .iter()
            .any(|record| record.question.id == "oq_candidate"
                && record.status == boss_protocol::OperatorQuestionStatus::Open)
    );

    let origin_after = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_eq!(origin_after.status, origin_before.status);
    assert_eq!(origin_after.autostart, origin_before.autostart);
    assert!(origin_after.description.contains("decision=\"Yes\""));
    assert!(!origin_after.description.contains("question_dismissed"));

    db.answer_operator_question(
        &second_question,
        OperatorAnswer::MultipleChoice {
            value: "Staging".into(),
        },
    )
    .unwrap();
    assert_eq!(reload_gap(&db, &second.id).state, "answered");
    assert_eq!(reload_gap(&db, &second.id).decision.as_deref(), Some("Staging"));
    assert_eq!(open_origin_gap_question_count(&db, &origin), 0);
    assert_eq!(work_counts(&db), counts_before);
}

#[test]
fn dismissal_records_the_gap_and_leaves_the_origin_alone() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let mut first_input = intake(&origin, "dismiss-1", BlockerKind::OwnerDecision);
    first_input.question = Some(yes_no_question());
    let first = recorded(db.record_origin_gap(&first_input).unwrap());
    let mut second_input = intake(&origin, "dismiss-2", BlockerKind::OwnerDecision);
    second_input.question = Some(yes_no_question());
    let second = recorded(db.record_origin_gap(&second_input).unwrap());
    let before = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();

    db.dismiss_operator_question_from(&open_question_id(&first), None, Some("not now"), "human", None)
        .unwrap();

    let dismissed = reload_gap(&db, &first.id);
    assert_eq!(dismissed.state, "dismissed");
    assert_eq!(dismissed.decision.as_deref(), Some("dismissed"));
    assert_eq!(dismissed.decision_note.as_deref(), Some("not now"));
    assert_eq!(reload_gap(&db, &second.id).state, "open");
    let after = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_eq!(after.status, before.status);
    assert_eq!(after.autostart, before.autostart);
    assert_ne!(after.blocked_reason.as_deref(), Some("question_dismissed"));
    assert!(after.description.contains("decision=\"dismissed\""));
}

#[test]
fn ordinary_origin_completion_does_not_withdraw_the_gap_question() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let mut input = intake(&origin, "completion", BlockerKind::OwnerDecision);
    input.question = Some(yes_no_question());
    let gap = recorded(db.record_origin_gap(&input).unwrap());
    let question_id = open_question_id(&gap);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'done', completed_at = ?2 WHERE id = ?1",
            params![origin, now_string()],
        )
        .unwrap();

    let question = db
        .list_operator_questions(&origin)
        .unwrap()
        .into_iter()
        .find(|record| record.question.id == question_id)
        .unwrap();
    assert_eq!(question.status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(reload_gap(&db, &gap.id).state, "open");

    db.answer_operator_question(&question_id, OperatorAnswer::YesNo { value: false })
        .unwrap();
    assert_eq!(reload_gap(&db, &gap.id).state, "answered");
    let origin_after = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert_eq!(origin_after.status, TaskStatus::Done);
}

#[test]
fn origin_deletion_closes_the_gap_and_question_but_keeps_the_record() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    let mut input = intake(&origin, "deletion", BlockerKind::OwnerDecision);
    input.question = Some(yes_no_question());
    let gap = recorded(db.record_origin_gap(&input).unwrap());
    let question_id = open_question_id(&gap);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET deleted_at = ?2 WHERE id = ?1",
            params![origin, now_string()],
        )
        .unwrap();

    let closed = reload_gap(&db, &gap.id);
    assert_eq!(closed.state, "closed");
    assert_eq!(closed.closure_reason.as_deref(), Some("origin_deleted"));
    let question = db
        .list_operator_questions(&origin)
        .unwrap()
        .into_iter()
        .find(|record| record.question.id == question_id)
        .unwrap();
    assert_eq!(question.status, boss_protocol::OperatorQuestionStatus::Withdrawn);
    assert!(
        db.origin_gaps_for_origin(&origin)
            .unwrap()
            .iter()
            .any(|stored| stored.id == gap.id)
    );
}

#[test]
fn deleting_a_revision_moves_its_gap_to_the_live_chain_root() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_active_chore(&db, &product, "Origin work");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/77' WHERE id = ?1",
            [&root],
        )
        .unwrap();
    let revision = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&root)
                .description("revision scope")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
    let mut input = intake(&revision.id, "revision-gap", BlockerKind::OwnerDecision);
    input.question = Some(yes_no_question());
    let gap = recorded(db.record_origin_gap(&input).unwrap());
    assert_eq!(gap.chain_root_id, root);
    let question_id = open_question_id(&gap);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET deleted_at = ?2 WHERE id = ?1",
            params![revision.id, now_string()],
        )
        .unwrap();

    let moved = reload_gap(&db, &gap.id);
    assert_eq!(moved.origin_task_id, root);
    assert_eq!(moved.state, "open");
    let question = db
        .list_operator_questions(&root)
        .unwrap()
        .into_iter()
        .find(|record| record.question.id == question_id)
        .unwrap();
    assert_eq!(question.status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(question.work_item_id, root);
}

#[test]
fn aggregation_groups_current_gaps_by_blocker_kind() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Investigate records");
    recorded(
        db.record_origin_gap(&intake(&origin, "agg-access", BlockerKind::Access))
            .unwrap(),
    );
    recorded(
        db.record_origin_gap(&intake(&origin, "agg-cred-1", BlockerKind::Credentials))
            .unwrap(),
    );
    recorded(
        db.record_origin_gap(&intake(&origin, "agg-cred-2", BlockerKind::Credentials))
            .unwrap(),
    );
    let mut decision = intake(&origin, "agg-decision", BlockerKind::OwnerDecision);
    decision.question = Some(yes_no_question());
    let decision = recorded(db.record_origin_gap(&decision).unwrap());
    assert_eq!(
        db.origin_gap_counts_by_blocker_kind(&product).unwrap(),
        vec![
            OriginGapKindCount {
                blocker_kind: BlockerKind::Access,
                count: 1,
            },
            OriginGapKindCount {
                blocker_kind: BlockerKind::Credentials,
                count: 2,
            },
            OriginGapKindCount {
                blocker_kind: BlockerKind::OwnerDecision,
                count: 1,
            },
        ]
    );
    db.answer_operator_question(&open_question_id(&decision), OperatorAnswer::YesNo { value: true })
        .unwrap();
    let counts = db.origin_gap_counts_by_blocker_kind(&product).unwrap();
    assert!(
        !counts
            .iter()
            .any(|count| count.blocker_kind == BlockerKind::OwnerDecision)
    );
    assert_eq!(
        db.origin_gaps_for_origin(&origin).unwrap().len(),
        4,
        "answered records stay queryable"
    );
}

#[test]
fn origin_gaps_migration_creates_the_table_on_upgrade() {
    let (dir, db) = open_db();
    let path = db.path().to_path_buf();
    {
        let conn = db.connect().unwrap();
        assert!(crate::schema_init::table_exists(&conn, "origin_gaps").unwrap());
        conn.execute_batch(
            "DROP TABLE origin_gaps;
             DELETE FROM schema_migrations WHERE id = '20261213_0500_origin_gaps';",
        )
        .unwrap();
        assert!(!crate::schema_init::table_exists(&conn, "origin_gaps").unwrap());
    }
    drop(db);

    let upgraded = WorkDb::open(path).unwrap();
    let conn = upgraded.connect().unwrap();
    assert!(crate::schema_init::table_exists(&conn, "origin_gaps").unwrap());
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261213_0500_origin_gaps'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(applied, 1);
    drop(dir);
}
