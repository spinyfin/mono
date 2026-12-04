//! Engine-created follow-ups wait for their unfinished originating work item,
//! and a matching `blocks` edge closes a worker's open "wait for X?" question.

use super::*;
use boss_protocol::{OperatorAnswer, OperatorAnswerType, OperatorQuestion, OperatorQuestionStatus};

fn followup_input(task_id: &str, name: &str) -> CreateAttentionInput {
    CreateAttentionInput::builder()
        .kind("followup")
        .association_task_id(task_id)
        .source_kind("task_transcript")
        .source_task_id(task_id)
        .proposed_name(name)
        .proposed_description("do the thing")
        .build()
}

fn origin_task(db: &WorkDb, product_id: &str, name: &str) -> Task {
    create_test_chore_manual(db, product_id.to_owned(), name)
}

fn set_state(db: &WorkDb, id: &str, status: &str, pr_url: Option<&str>) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = ?2, pr_url = ?3 WHERE id = ?1",
            rusqlite::params![id, status, pr_url],
        )
        .unwrap();
}

fn task(db: &WorkDb, id: &str) -> Task {
    query_task(&db.connect().unwrap(), id).unwrap().unwrap()
}

fn prerequisite_ids(db: &WorkDb, id: &str) -> Vec<String> {
    db.list_dependencies(boss_protocol::ListDependenciesInput {
        work_item: id.to_owned(),
        direction: Some(boss_protocol::DependencyDirection::Prereqs),
    })
    .unwrap()
    .prerequisites
    .into_iter()
    .map(|edge| edge.prerequisite_id)
    .collect()
}

/// Approve two follow-ups raised from one origin in a single group action.
fn approve_two(db: &WorkDb, origin_id: &str, checker: &FakePrStateChecker) -> Vec<String> {
    let (a, _) = db
        .create_attention(followup_input(origin_id, "Deferred: drain A"))
        .unwrap();
    let (b, _) = db
        .create_attention(followup_input(origin_id, "Deferred: drain B"))
        .unwrap();
    db.answer_attention(&a.id, None, false, false).unwrap();
    let group = db.answer_attention(&b.id, None, false, false).unwrap();
    db.action_attention_group(&group.id, false, &Default::default(), checker)
        .unwrap()
        .produced_work_item_ids
}

#[test]
fn followups_from_in_review_origin_without_a_bound_pr_each_wait_on_it() {
    let db = WorkDb::open(temp_db_path("followup-gating-no-pr")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Origin chore");
    // In flight, but no PR url on the row (the observed shape).
    set_state(&db, &origin.id, "in_review", None);

    let ids = approve_two(&db, &origin.id, &FakePrStateChecker::always(PrOpenState::Open));
    assert_eq!(ids.len(), 2);
    db.reconcile_product_executions(&product.id).unwrap();
    for id in &ids {
        let created = task(&db, id);
        assert_eq!(created.status, TaskStatus::Blocked);
        assert_eq!(created.blocked_reason.as_deref(), Some("dependency"));
        assert_eq!(prerequisite_ids(&db, id), vec![origin.id.clone()]);
        let exec = db.latest_execution_for_work_item(id).unwrap().unwrap();
        assert_eq!(exec.status, ExecutionStatus::WaitingDependency);
    }

    // The origin lands: every follow-up becomes dispatchable.
    db.update_work_item(
        &origin.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    for id in &ids {
        assert_eq!(task(&db, id).status, TaskStatus::Todo);
        let exec = db.latest_execution_for_work_item(id).unwrap().unwrap();
        assert_eq!(exec.status, ExecutionStatus::Ready);
    }
}

#[test]
fn followups_from_an_open_pr_origin_each_wait_on_it() {
    let db = WorkDb::open(temp_db_path("followup-gating-open-pr")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Origin chore");
    set_state(
        &db,
        &origin.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/77"),
    );

    let ids = approve_two(&db, &origin.id, &FakePrStateChecker::always(PrOpenState::Open));
    assert_eq!(ids.len(), 2);
    for id in &ids {
        assert_eq!(prerequisite_ids(&db, id), vec![origin.id.clone()]);
        assert_eq!(task(&db, id).status, TaskStatus::Blocked);
    }
}

#[test]
fn followups_from_a_merged_origin_are_not_gated() {
    let db = WorkDb::open(temp_db_path("followup-gating-merged")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Origin chore");
    set_state(
        &db,
        &origin.id,
        "done",
        Some("https://github.com/spinyfin/mono/pull/78"),
    );

    let ids = approve_two(&db, &origin.id, &FakePrStateChecker::always(PrOpenState::Merged));
    assert_eq!(ids.len(), 2);
    for id in &ids {
        assert!(prerequisite_ids(&db, id).is_empty());
        assert_ne!(task(&db, id).status, TaskStatus::Blocked);
    }
}

#[test]
fn review_findings_followup_helper_gates_only_unfinished_origins() {
    let db = WorkDb::open(temp_db_path("followup-gating-origin-helper")).unwrap();
    let product = create_test_product(&db);
    let open = origin_task(&db, &product.id, "Open origin");
    let done = origin_task(&db, &product.id, "Merged origin");
    set_state(&db, &open.id, "in_review", None);
    set_state(&db, &done.id, "done", None);
    let conn = db.connect().unwrap();
    assert_eq!(
        review_findings_followup::unfinished_origin_dependency(&conn, &open.id).unwrap(),
        vec![open.id.clone()]
    );
    assert!(
        review_findings_followup::unfinished_origin_dependency(&conn, &done.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        review_findings_followup::unfinished_origin_dependency(&conn, "task_missing")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn revisions_get_no_dependency_edge() {
    let db = WorkDb::open(temp_db_path("followup-gating-revision")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Origin chore");
    set_state(
        &db,
        &origin.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/79"),
    );
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(origin.id.clone())
                .description("address review")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert!(prerequisite_ids(&db, &revision.id).is_empty());
}

// ── Matching edge closes the open link question ─────────────────────────────

fn link_question(prerequisite: &Task) -> OperatorQuestion {
    OperatorQuestion {
        text: "Wait?".into(),
        answer_type: OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: Some(prerequisite.id.clone()),
            existing_pr: None,
            work_item_id: prerequisite.id.clone(),
            name: prerequisite.name.clone(),
            pr_url: None,
        },
        explanation: "The other change is not on main yet.".into(),
    }
}

/// Store `question` as the asking task's open question and park it the way the
/// stopped run does.
fn ask(db: &WorkDb, asking: &Task, question: &OperatorQuestion) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&asking.id)
                .kind(ExecutionKind::ChoreImplementation)
                .repo_remote_url(crate::test_support::TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    crate::pr_flow::insert_question(&conn, &execution.id, "prop_edge", question).unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        [&asking.id],
    )
    .unwrap();
}

fn add_edge(db: &WorkDb, dependent: &str, prerequisite: &str) {
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: dependent.to_owned(),
        prerequisite: prerequisite.to_owned(),
        relation: None,
    })
    .unwrap();
}

#[test]
fn matching_edge_answers_the_open_link_question() {
    let db = WorkDb::open(temp_db_path("edge-closes-question")).unwrap();
    let product = create_test_product(&db);
    let asking = origin_task(&db, &product.id, "Asking");
    let prerequisite = origin_task(&db, &product.id, "Prerequisite");
    ask(&db, &asking, &link_question(&prerequisite));

    add_edge(&db, &asking.id, &prerequisite.id);

    let records = db.list_operator_questions(&asking.id).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, OperatorQuestionStatus::Answered);
    assert_eq!(records[0].answer, Some(OperatorAnswer::YesNo { value: true }));
    assert_eq!(
        records[0].answered_by.as_deref(),
        Some(crate::prerequisite_edge_resolution::ANSWERED_BY_DEPENDENCY_EDGE)
    );
    let parked = task(&db, &asking.id);
    assert_eq!(parked.status, TaskStatus::Blocked);
    assert_eq!(parked.blocked_reason.as_deref(), Some("dependency"));
}

#[test]
fn non_matching_edge_leaves_the_link_question_open() {
    let db = WorkDb::open(temp_db_path("edge-other-prereq")).unwrap();
    let product = create_test_product(&db);
    let asking = origin_task(&db, &product.id, "Asking");
    let named = origin_task(&db, &product.id, "Named prerequisite");
    let other = origin_task(&db, &product.id, "Unrelated prerequisite");
    ask(&db, &asking, &link_question(&named));

    add_edge(&db, &asking.id, &other.id);

    let records = db.list_operator_questions(&asking.id).unwrap();
    assert_eq!(records[0].status, OperatorQuestionStatus::Open);
    assert!(records[0].answer.is_none());
}

#[test]
fn matching_edge_leaves_other_question_kinds_open() {
    let db = WorkDb::open(temp_db_path("edge-other-kind")).unwrap();
    let product = create_test_product(&db);
    let asking = origin_task(&db, &product.id, "Asking");
    let prerequisite = origin_task(&db, &product.id, "Prerequisite");
    ask(
        &db,
        &asking,
        &OperatorQuestion {
            text: "Proceed with the migration?".into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "It touches the schema.".into(),
        },
    );

    add_edge(&db, &asking.id, &prerequisite.id);

    let records = db.list_operator_questions(&asking.id).unwrap();
    assert_eq!(records[0].status, OperatorQuestionStatus::Open);
}
