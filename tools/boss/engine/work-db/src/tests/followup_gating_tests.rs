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
        .proposed_depends_on_origin(true)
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
    // In flight, with no PR url recorded on the row.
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
fn unfinished_origin_dependency_walks_to_chain_root_and_gates_only_unfinished() {
    let db = WorkDb::open(temp_db_path("followup-gating-origin-helper")).unwrap();
    let product = create_test_product(&db);
    let open = origin_task(&db, &product.id, "Open origin");
    let done = origin_task(&db, &product.id, "Merged origin");
    set_state(
        &db,
        &open.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/76"),
    );
    set_state(&db, &done.id, "done", None);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(open.id.clone())
                .description("follow-up revision on open root")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    assert_eq!(
        dep_helpers::unfinished_origin_dependency(&conn, &open.id).unwrap(),
        vec![open.id.clone()]
    );
    assert_eq!(
        dep_helpers::unfinished_origin_dependency(&conn, &revision.id).unwrap(),
        vec![open.id.clone()]
    );
    assert!(
        dep_helpers::unfinished_origin_dependency(&conn, &done.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        dep_helpers::unfinished_origin_dependency(&conn, "task_missing")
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

/// Store the declaration while its asking execution is still running.
fn store_live_question(db: &WorkDb, asking: &Task, question: &OperatorQuestion) -> String {
    let execution = request_manual_execution(db, &asking.id);
    db.start_execution_run(
        &execution.id,
        "worker-ask",
        "repo-test",
        "lease-test",
        "ws-test",
        "/tmp/ws-test",
    )
    .unwrap();
    {
        let conn = db.connect().unwrap();
        crate::pr_flow::insert_question(&conn, &execution.id, "prop_edge", question).unwrap();
    }
    execution.id
}

fn ask(db: &WorkDb, asking: &Task, question: &OperatorQuestion) {
    let execution_id = store_live_question(db, asking, question);
    db.record_worker_awaiting_operator_answer(&execution_id, "needs prerequisite", question)
        .unwrap()
        .expect("live execution parks the asking task");
    let parked = task(db, &asking.id);
    assert_eq!(parked.status, TaskStatus::Blocked);
    assert_eq!(parked.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(!parked.autostart, "worker question path must clear autostart");
    assert_eq!(
        db.latest_execution_for_work_item(&asking.id).unwrap().unwrap().status,
        ExecutionStatus::Failed
    );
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
    assert!(parked.autostart, "edge-answered question must restore autostart");
    assert_eq!(
        parked.blocked_detail.as_deref(),
        Some("Answered · waits for Prerequisite")
    );
    assert_eq!(
        db.latest_execution_for_work_item(&asking.id).unwrap().unwrap().status,
        ExecutionStatus::WaitingDependency
    );

    // Once the prerequisite finishes, the dependent returns to todo with a
    // ready continuation and no autostart_disabled admission blocker.
    db.update_work_item(
        &prerequisite.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let resumed = task(&db, &asking.id);
    assert_eq!(resumed.status, TaskStatus::Todo);
    assert!(resumed.autostart);
    assert_eq!(
        db.latest_execution_for_work_item(&asking.id).unwrap().unwrap().status,
        ExecutionStatus::Ready
    );
    let facts = db.dispatch_admission_facts(&asking.id).unwrap();
    assert!(!facts.autostart_disabled, "autostart blocker must be cleared");
}

#[test]
fn matching_edge_to_already_done_prerequisite_queues_ready_continuation() {
    let db = WorkDb::open(temp_db_path("edge-done-prereq")).unwrap();
    let product = create_test_product(&db);
    let asking = origin_task(&db, &product.id, "Asking");
    let prerequisite = origin_task(&db, &product.id, "Already Done");
    ask(&db, &asking, &link_question(&prerequisite));

    // Prerequisite finishes before the matching edge is added.
    set_state(&db, &prerequisite.id, "done", None);

    add_edge(&db, &asking.id, &prerequisite.id);

    let records = db.list_operator_questions(&asking.id).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, OperatorQuestionStatus::Answered);
    assert_eq!(records[0].answer, Some(OperatorAnswer::YesNo { value: true }));
    assert_eq!(
        records[0].answered_by.as_deref(),
        Some(crate::prerequisite_edge_resolution::ANSWERED_BY_DEPENDENCY_EDGE)
    );
    let resumed = task(&db, &asking.id);
    assert_eq!(resumed.status, TaskStatus::Todo);
    assert_eq!(resumed.blocked_reason, None);
    assert!(resumed.autostart);
    assert_eq!(
        db.latest_execution_for_work_item(&asking.id).unwrap().unwrap().status,
        ExecutionStatus::Ready,
        "an already-satisfied prerequisite must queue a ready continuation instead of stranding the task",
    );
    let facts = db.dispatch_admission_facts(&asking.id).unwrap();
    assert!(!facts.autostart_disabled);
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

// ── Deferred-scope "Create task" gating ─────────────────────────────────────

fn file_deferred_scope(db: &WorkDb, execution_id: &str, summary: &str) -> WorkAttentionItem {
    let marker = format!("[deferred-scope] summary=\"{summary}\" reason=\"separate concern\"");
    db.create_attention_item(CreateAttentionItemInput {
        execution_id: Some(execution_id.to_owned()),
        work_item_id: None,
        kind: boss_engine_storage_values::attention_kinds::DEFERRED_SCOPE_ATTENTION_KIND.to_owned(),
        status: None,
        title: "Worker deferred scope".to_owned(),
        body_markdown: format!("Worker deferred scope.\n\n```\n{marker}\n```"),
        resolved_at: None,
    })
    .unwrap()
}

#[test]
fn deferred_scope_create_task_from_in_review_origin_waits_for_triage_even_after_origin_done() {
    let db = WorkDb::open(temp_db_path("deferred-scope-in-review")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Origin chore");
    set_state(
        &db,
        &origin.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/81"),
    );
    let exec = create_ready_chore_execution(&db, origin.id.clone());
    let attn = file_deferred_scope(&db, &exec.id, "Wire secondary path");

    let (_, created) = db.create_task_from_deferred_scope_attention(&attn.id).unwrap();
    db.reconcile_product_executions(&product.id).unwrap();

    let created = task(&db, &created.id);
    assert_eq!(created.status, TaskStatus::Todo);
    assert!(!created.autostart);
    assert_eq!(created.blocked_reason, None);
    assert_eq!(prerequisite_ids(&db, &created.id), vec![origin.id.clone()]);
    assert!(db.latest_execution_for_work_item(&created.id).unwrap().is_none());

    db.update_work_item(
        &origin.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(task(&db, &created.id).status, TaskStatus::Todo);
    assert!(db.latest_execution_for_work_item(&created.id).unwrap().is_none());
}

#[test]
fn deferred_scope_create_task_from_satisfied_origin_is_not_gated() {
    let db = WorkDb::open(temp_db_path("deferred-scope-done")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Done origin");
    set_state(
        &db,
        &origin.id,
        "done",
        Some("https://github.com/spinyfin/mono/pull/82"),
    );
    let exec = create_ready_chore_execution(&db, origin.id.clone());
    let attn = file_deferred_scope(&db, &exec.id, "Post-merge cleanup");

    let (_, created) = db.create_task_from_deferred_scope_attention(&attn.id).unwrap();
    assert!(prerequisite_ids(&db, &created.id).is_empty());
    assert_ne!(task(&db, &created.id).status, TaskStatus::Blocked);
}

#[test]
fn deferred_scope_create_task_from_revision_origin_gates_on_chain_root() {
    let db = WorkDb::open(temp_db_path("deferred-scope-revision")).unwrap();
    let product = create_test_product(&db);
    let root = origin_task(&db, &product.id, "Root PR chore");
    set_state(
        &db,
        &root.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/83"),
    );
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root.id.clone())
                .description("address review")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let rev_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .repo_remote_url(crate::test_support::TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();
    let attn = file_deferred_scope(&db, &rev_exec.id, "Follow-up from revision");

    let (_, created) = db.create_task_from_deferred_scope_attention(&attn.id).unwrap();
    assert_eq!(
        prerequisite_ids(&db, &created.id),
        vec![root.id.clone()],
        "deferred-scope follow-up from a revision must gate on the PR-owning chain root",
    );
    assert_eq!(task(&db, &created.id).status, TaskStatus::Todo);
    assert!(!task(&db, &created.id).autostart);
    assert_eq!(task(&db, &created.id).blocked_reason, None);
}

// ── Scope-gate "follow up" choice end-to-end gating ─────────────────────────

fn scope_expanding_finding() -> boss_pr_review::ConsolidatedFinding {
    boss_pr_review::ConsolidatedFinding::builder()
        .id("C1")
        .severity(boss_pr_review::ReviewFindingSeverity::High)
        .category(boss_pr_review::ReviewFindingCategory::Correctness)
        .confidence(boss_pr_review::ReviewFindingConfidence::High)
        .file("src/store.rs")
        .title("Backfill stored rows")
        .detail("Requires a separate backfill pass.")
        .sources(vec!["claude-1".to_owned()])
        .scope_expanding(true)
        .scope_reason("A")
        .build()
}

fn find_task_by_created_via(db: &WorkDb, created_via: &str) -> Task {
    let conn = db.connect().unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM tasks WHERE created_via = ?1 AND deleted_at IS NULL",
            [created_via],
            |row| row.get(0),
        )
        .unwrap();
    query_task(&conn, &id).unwrap().unwrap()
}

#[test]
fn scope_gate_followup_from_in_review_root_waits_until_root_is_done() {
    let db = WorkDb::open(temp_db_path("scope-gate-in-review")).unwrap();
    let product = create_test_product(&db);
    let root = origin_task(&db, &product.id, "Open PR root");
    let pr_url = "https://github.com/spinyfin/mono/pull/84";
    set_state(&db, &root.id, "in_review", Some(pr_url));
    let root = task(&db, &root.id);

    let proposal_id = "prop_scope_in_review";
    let decision = db
        .test_raise_review_scope_gate_decision(&root, &root.id, proposal_id, 84, pr_url, &[scope_expanding_finding()])
        .unwrap();
    db.answer_operator_question(
        &decision.id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C1".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
    )
    .unwrap();

    db.reconcile_product_executions(&product.id).unwrap();
    let followup = find_task_by_created_via(&db, &format!("{CREATED_VIA_FOLLOWUP_PREFIX}{proposal_id}"));
    assert_eq!(prerequisite_ids(&db, &followup.id), vec![root.id.clone()]);
    assert_eq!(followup.status, TaskStatus::Blocked);
    assert_eq!(followup.blocked_reason.as_deref(), Some("dependency"));
    let exec = db.latest_execution_for_work_item(&followup.id).unwrap().unwrap();
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);

    db.update_work_item(
        &root.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(task(&db, &followup.id).status, TaskStatus::Todo);
    assert_eq!(
        db.latest_execution_for_work_item(&followup.id).unwrap().unwrap().status,
        ExecutionStatus::Ready
    );
}

#[test]
fn scope_gate_followup_from_merged_root_is_not_gated() {
    let db = WorkDb::open(temp_db_path("scope-gate-merged")).unwrap();
    let product = create_test_product(&db);
    let root = origin_task(&db, &product.id, "Merged PR root");
    let pr_url = "https://github.com/spinyfin/mono/pull/85";
    set_state(&db, &root.id, "in_review", Some(pr_url));
    let root = task(&db, &root.id);

    let proposal_id = "prop_scope_merged";
    let decision = db
        .test_raise_review_scope_gate_decision(&root, &root.id, proposal_id, 85, pr_url, &[scope_expanding_finding()])
        .unwrap();
    // Root merges before the owner picks "follow up".
    set_state(&db, &root.id, "done", Some(pr_url));

    db.answer_operator_question(
        &decision.id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C1".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
    )
    .unwrap();

    db.reconcile_product_executions(&product.id).unwrap();
    let followup = find_task_by_created_via(&db, &format!("{CREATED_VIA_FOLLOWUP_PREFIX}{proposal_id}"));
    assert!(prerequisite_ids(&db, &followup.id).is_empty());
    assert_eq!(followup.status, TaskStatus::Todo);
    assert_eq!(
        db.latest_execution_for_work_item(&followup.id).unwrap().unwrap().status,
        ExecutionStatus::Ready
    );
}

#[test]
fn scope_gate_in_scope_revision_from_in_review_root_is_not_gated() {
    let db = WorkDb::open(temp_db_path("scope-gate-in-scope-revision")).unwrap();
    let product = create_test_product(&db);
    let root = origin_task(&db, &product.id, "Open PR root");
    let pr_url = "https://github.com/spinyfin/mono/pull/86";
    set_state(&db, &root.id, "in_review", Some(pr_url));
    let root = task(&db, &root.id);

    let proposal_id = "prop_scope_in_scope";
    let decision = db
        .test_raise_review_scope_gate_decision(&root, &root.id, proposal_id, 86, pr_url, &[scope_expanding_finding()])
        .unwrap();
    db.answer_operator_question_with(
        &decision.id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C1".to_owned(), CHOICE_IN_SCOPE.to_owned())]),
        },
        &FakePrStateChecker::always(PrOpenState::Open),
    )
    .unwrap();

    db.reconcile_product_executions(&product.id).unwrap();
    let revision = find_task_by_created_via(&db, &format!("{CREATED_VIA_ACCEPTED_PREFIX}{proposal_id}"));
    assert_eq!(revision.kind, TaskKind::Revision);
    assert!(prerequisite_ids(&db, &revision.id).is_empty());
    assert_ne!(revision.status, TaskStatus::Blocked);
    assert_ne!(revision.blocked_reason.as_deref(), Some("dependency"));
}

#[test]
fn edge_before_asking_completion_keeps_a_continuation() {
    for already_done in [false, true] {
        let db = WorkDb::open(temp_db_path("edge-before-completion")).unwrap();
        let product = create_test_product(&db);
        let asking = origin_task(&db, &product.id, "Asking");
        let prerequisite = origin_task(&db, &product.id, "Prerequisite");
        let question = link_question(&prerequisite);
        let execution_id = store_live_question(&db, &asking, &question);
        if already_done {
            set_state(&db, &prerequisite.id, "done", None);
        }
        add_edge(&db, &asking.id, &prerequisite.id);
        // Delayed worker completion must not recreate or re-park the question.
        db.record_worker_awaiting_operator_answer(&execution_id, "needs prerequisite", &question)
            .unwrap();
        db.update_work_item(
            &prerequisite.id,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(task(&db, &asking.id).status, TaskStatus::Todo);
        assert!(task(&db, &asking.id).autostart);
        assert_eq!(
            db.latest_execution_for_work_item(&asking.id).unwrap().unwrap().status,
            ExecutionStatus::Ready
        );
        assert!(
            db.list_operator_questions(&asking.id)
                .unwrap()
                .iter()
                .all(|q| q.status == OperatorQuestionStatus::Answered)
        );
    }
}

#[test]
fn edge_answers_linked_waiter_and_preserves_other_questions() {
    for (edge_on_owner, same_prerequisite) in [(false, true), (true, true), (true, false)] {
        let db = WorkDb::open(temp_db_path("edge-linked-waiter")).unwrap();
        let product = create_test_product(&db);
        let owner = origin_task(&db, &product.id, "Owner");
        let waiter = origin_task(&db, &product.id, "Waiter");
        let prerequisite = origin_task(&db, &product.id, "Prerequisite");
        let other = origin_task(&db, &product.id, "Other prerequisite");
        ask(&db, &owner, &link_question(&prerequisite));
        let owner_question = db.list_operator_questions(&owner.id).unwrap().remove(0);
        let question = link_question(if same_prerequisite { &prerequisite } else { &other });
        let execution_id = store_live_question(&db, &waiter, &question);
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "DELETE FROM operator_questions WHERE execution_id = ?1",
                [&execution_id],
            )
            .unwrap();
            crate::question_dedup::link_to_existing_question(
                &conn,
                &owner_question.question.id,
                &waiter.id,
                &execution_id,
                "prop_link",
                &question,
            )
            .unwrap();
        }
        db.record_worker_awaiting_operator_answer(&execution_id, "wait", &question)
            .unwrap();
        let target = if edge_on_owner { &owner } else { &waiter };
        add_edge(&db, &target.id, &prerequisite.id);
        let answered = db.list_operator_questions(&target.id).unwrap();
        assert_eq!(answered[0].status, OperatorQuestionStatus::Answered);
        assert_eq!(answered[0].answered_by.as_deref(), Some("dependency_edge"));
        assert_eq!(
            db.latest_execution_for_work_item(&target.id).unwrap().unwrap().status,
            ExecutionStatus::WaitingDependency
        );
        let untouched = if edge_on_owner { &waiter } else { &owner };
        assert_eq!(
            db.list_operator_questions(&untouched.id).unwrap()[0].status,
            OperatorQuestionStatus::Open
        );
        assert_eq!(
            task(&db, &untouched.id).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
        let conn = db.connect().unwrap();
        let dangling: i64 = conn.query_row("SELECT COUNT(*) FROM operator_question_links l JOIN operator_questions q ON q.id = l.canonical_question_id WHERE l.status = 'open' AND q.status != 'open'", [], |r| r.get(0)).unwrap();
        assert_eq!(dangling, 0);
        drop(conn);
        // A promoted waiter retains its own prerequisite and remains usable.
        if edge_on_owner {
            let waiter_prerequisite = if same_prerequisite { &prerequisite } else { &other };
            add_edge(&db, &waiter.id, &waiter_prerequisite.id);
            let records = db.list_operator_questions(&waiter.id).unwrap();
            assert_eq!(records[0].status, OperatorQuestionStatus::Answered);
            assert_eq!(records[0].answered_by.as_deref(), Some("dependency_edge"));
        }
        db.update_work_item(
            &prerequisite.id,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            db.latest_execution_for_work_item(&target.id).unwrap().unwrap().status,
            ExecutionStatus::Ready
        );
    }
}

#[test]
fn cli_add_dependency_records_human_for_link_resolve_and_engine_for_auto_block() {
    let db = WorkDb::open(temp_db_path("cli-add-dep-actors")).unwrap();
    let product = create_test_product(&db);

    // Case 1: unfinished prerequisite — link resolution is attributed to human,
    // while the subsequent dependency auto-block is attributed to engine.
    let gated_asking = origin_task(&db, &product.id, "Gated asking");
    let open_prereq = origin_task(&db, &product.id, "Open prereq");
    ask(&db, &gated_asking, &link_question(&open_prereq));
    add_edge(&db, &gated_asking.id, &open_prereq.id);

    let parked = task(&db, &gated_asking.id);
    assert_eq!(parked.status, TaskStatus::Blocked);
    assert_eq!(parked.last_status_actor, "engine");

    let conn = db.connect().unwrap();
    let resolve_actor: String = conn
        .query_row(
            "SELECT actor FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'status' AND basis = 'resolve_matching_link_question'",
            [&gated_asking.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(resolve_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    let block_actor: String = conn
        .query_row(
            "SELECT actor FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'status' AND basis = 'maybe_engine_block_dependent'",
            [&gated_asking.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(block_actor, "engine");
    drop(conn);

    // Case 2: already-done prerequisite — no auto-block runs, so the restored
    // todo task retains `human` as its `last_status_actor`.
    let ready_asking = origin_task(&db, &product.id, "Ready asking");
    let done_prereq = origin_task(&db, &product.id, "Done prereq");
    ask(&db, &ready_asking, &link_question(&done_prereq));
    set_state(&db, &done_prereq.id, "done", None);
    add_edge(&db, &ready_asking.id, &done_prereq.id);

    let resumed = task(&db, &ready_asking.id);
    assert_eq!(resumed.status, TaskStatus::Todo);
    assert_eq!(resumed.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    let conn = db.connect().unwrap();
    let ready_resolve_actor: String = conn
        .query_row(
            "SELECT actor FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'status' AND basis = 'resolve_matching_link_question'",
            [&ready_asking.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ready_resolve_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
}

// ── Selective follow-up origin gating & blocking-chain cycle guard ───────────

fn start_execution_for(db: &WorkDb, work_item_id: &str, kind: ExecutionKind) -> String {
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(kind)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(crate::test_support::TEST_REPO_REMOTE_URL)
                .build(),
        )
        .unwrap();
    db.start_execution_run(&exec.id, "worker-fu", "repo-fu", "lease-fu", "ws-fu", "/tmp/ws-fu")
        .unwrap();
    exec.id
}

fn submit_staged_followup_proposal(
    db: &WorkDb,
    execution_id: &str,
    work_item_id: &str,
    key: &str,
    name: &str,
    depends_on_origin: Option<bool>,
) -> crate::SubmitWorkerProposalOutcome {
    let payload = serde_json::to_string(
        &boss_protocol::FollowupTaskProposalPayload::builder()
            .proposed_name(name)
            .proposed_description("Fix deterministic regression or extend feature.")
            .rationale("Found while reviewing or implementing.")
            .proposed_work_kind("chore")
            .maybe_depends_on_origin(depends_on_origin)
            .build(),
    )
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        crate::SubmitWorkerProposalInput {
            execution_id,
            work_item_id,
            kind: boss_protocol::ProposalKind::FollowupTask,
            payload_json: &payload,
            idempotency_key: key,
        },
        crate::ProposalApplyFlags {
            background_coordinator: true,
            bg_coordinator_followup_triage: true,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap()
}

fn claim_followup_event(db: &WorkDb, work_item_id: &str, token: &str) -> crate::gatekeeper_guard::GatekeeperBinding {
    let event = db
        .get_active_gatekeeper_event_for_item(work_item_id)
        .unwrap()
        .expect("queued followup_proposals event must exist");
    db.mark_gatekeeper_event_evaluating(&event.id, Some(token))
        .unwrap()
        .unwrap();
    crate::gatekeeper_guard::GatekeeperBinding {
        event_id: event.id,
        spawn_token: token.to_owned(),
    }
}

#[test]
fn followup_fixing_main_accepted_from_review_item_creates_no_edge_and_unblocks_ci_fix_link() {
    let db = WorkDb::open(temp_db_path("followup-main-fix-from-review")).unwrap();
    let product = create_test_product(&db);
    let pr_root = origin_task(&db, &product.id, "Feature PR under review");
    let pr_url = "https://github.com/spinyfin/mono/pull/4838";
    set_state(&db, &pr_root.id, "in_review", Some(pr_url));

    let open_checker = FakePrStateChecker::always(PrOpenState::Open);
    let review_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(pr_root.id.clone())
                .description("Address PR review")
                .created_via(format!("{}exec_rev_1", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &open_checker,
        )
        .unwrap();
    let ci_fix_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(pr_root.id.clone())
                .description("Repair red CI on PR")
                .created_via(format!("{}rem_1", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                .build(),
            &open_checker,
        )
        .unwrap();

    // 1. Background coordinator accepts a main-fix follow-up proposed from the review item
    //    (default `depends_on_origin: None` -> no edge).
    let review_exec = start_execution_for(&db, &review_rev.id, ExecutionKind::RevisionImplementation);
    let p_main = submit_staged_followup_proposal(
        &db,
        &review_exec,
        &review_rev.id,
        "fu-main-fix",
        "Fix board-rendering SQLite step count regression on main",
        None,
    );
    // Coordinator override `--depends-on-origin=false` also clears a mistaken `true` from a worker.
    let p_overridden = submit_staged_followup_proposal(
        &db,
        &review_exec,
        &review_rev.id,
        "fu-main-overridden",
        "Fix secondary flake on main",
        Some(true),
    );
    let binding = claim_followup_event(&db, &review_rev.id, "tok-review-main-fix");

    let accepted_main = db
        .triage_followup_proposal(
            &binding,
            &p_main.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                shape: crate::tests::small_followup_shape(),
                overrides: Default::default(),
                reason: Some("Independent main regression".to_owned()),
            },
        )
        .unwrap()
        .created_task_id
        .unwrap();
    assert!(
        prerequisite_ids(&db, &accepted_main).is_empty(),
        "main-fix follow-up accepted from a review item must get no dependency edge"
    );
    assert_eq!(task(&db, &accepted_main).status, TaskStatus::Todo);

    let accepted_overridden = db
        .triage_followup_proposal(
            &binding,
            &p_overridden.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                shape: crate::tests::small_followup_shape(),
                overrides: boss_protocol::FollowupMemberOverride::builder()
                    .depends_on_origin(false)
                    .build(),
                reason: Some("Verified independent of originating PR diff".to_owned()),
            },
        )
        .unwrap()
        .created_task_id
        .unwrap();
    assert!(
        prerequisite_ids(&db, &accepted_overridden).is_empty(),
        "coordinator depends_on_origin=false override must prevent a spurious origin edge"
    );

    // Because the main-fix chore has no edge onto PR #4838, PR #4838's CI-fix revision
    // can now link the main-fix chore as its prerequisite without hitting a cycle.
    add_edge(&db, &ci_fix_rev.id, &accepted_main);
    assert!(prerequisite_ids(&db, &ci_fix_rev.id).contains(&accepted_main));

    // 2. Human batch-accept of an unspecified follow-up from an open-PR review item
    //    also defaults to no edge (and does not even invoke a live PR checker).
    struct UncalledPrStateChecker;
    impl crate::PrStateChecker for UncalledPrStateChecker {
        fn check(&self, url: &str) -> anyhow::Result<PrOpenState> {
            panic!("independent follow-up acceptance must not probe live PR state for {url}");
        }
    }
    let (human_attn, _) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&review_rev.id)
                .source_kind("task_transcript")
                .source_task_id(&review_rev.id)
                .proposed_name("Fix another main-branch test regression")
                .proposed_description("Independent main fix")
                .build(),
        )
        .unwrap();
    let human_group = db.answer_attention(&human_attn.id, None, false, false).unwrap();
    let human_created = db
        .action_attention_group(&human_group.id, false, &Default::default(), &UncalledPrStateChecker)
        .unwrap()
        .produced_work_item_ids;
    assert_eq!(human_created.len(), 1);
    assert!(prerequisite_ids(&db, &human_created[0]).is_empty());
    assert_eq!(task(&db, &human_created[0]).status, TaskStatus::Todo);
}

#[test]
fn followup_building_on_originating_pr_changes_creates_blocks_edge() {
    let db = WorkDb::open(temp_db_path("followup-builds-on-origin-pr")).unwrap();
    let product = create_test_product(&db);
    let pr_root = origin_task(&db, &product.id, "Add batch cursor transport");
    set_state(
        &db,
        &pr_root.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/4840"),
    );

    let open_checker = FakePrStateChecker::always(PrOpenState::Open);
    let review_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(pr_root.id.clone())
                .description("Review batch cursor transport")
                .created_via(format!("{}exec_rev_2", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &open_checker,
        )
        .unwrap();
    let review_exec = start_execution_for(&db, &review_rev.id, ExecutionKind::RevisionImplementation);

    // Worker explicitly marks `depends_on_origin: true`; coordinator also upgrades an
    // unspecified proposal to `depends_on_origin: true` after inspecting the PR diff.
    let p_worker = submit_staged_followup_proposal(
        &db,
        &review_exec,
        &review_rev.id,
        "fu-builds-1",
        "Add pagination metrics to new batch cursor transport",
        Some(true),
    );
    let p_coord = submit_staged_followup_proposal(
        &db,
        &review_exec,
        &review_rev.id,
        "fu-builds-2",
        "Extend batch cursor retry policy",
        None,
    );
    let binding = claim_followup_event(&db, &review_rev.id, "tok-builds-on-pr");
    let event = db.get_gatekeeper_event(&binding.event_id).unwrap().unwrap();
    let batch_json: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
    assert_eq!(
        batch_json["proposals"][0]["proposed_depends_on_origin"],
        serde_json::json!(true)
    );

    let created_worker = db
        .triage_followup_proposal(
            &binding,
            &p_worker.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                shape: crate::tests::small_followup_shape(),
                overrides: Default::default(),
                reason: Some("Touches new transport module added in PR".to_owned()),
            },
        )
        .unwrap()
        .created_task_id
        .unwrap();
    assert_eq!(prerequisite_ids(&db, &created_worker), vec![pr_root.id.clone()]);
    assert_eq!(task(&db, &created_worker).status, TaskStatus::Blocked);
    assert_eq!(task(&db, &created_worker).blocked_reason.as_deref(), Some("dependency"));

    let created_coord = db
        .triage_followup_proposal(
            &binding,
            &p_coord.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                shape: crate::tests::small_followup_shape(),
                overrides: boss_protocol::FollowupMemberOverride::builder()
                    .depends_on_origin(true)
                    .build(),
                reason: Some("Modifies retry struct introduced in originating PR".to_owned()),
            },
        )
        .unwrap()
        .created_task_id
        .unwrap();
    assert_eq!(prerequisite_ids(&db, &created_coord), vec![pr_root.id.clone()]);
    assert_eq!(task(&db, &created_coord).status, TaskStatus::Blocked);
}

#[test]
fn acceptance_that_would_cycle_with_existing_ci_fix_or_blocker_skips_edge_and_records_audit() {
    // Case 1: CI-fix revision on the originating PR is already blocked waiting to create
    // the prerequisite task (`CreatePrerequisiteTask`), and a proposal from the review item
    // mistakenly requests `depends_on_origin = true`.
    let db = WorkDb::open(temp_db_path("followup-cycle-ci-fix-prereq-question")).unwrap();
    let product = create_test_product(&db);
    let pr_root = origin_task(&db, &product.id, "PR blocked by main regression");
    set_state(
        &db,
        &pr_root.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/4838"),
    );

    let open_checker = FakePrStateChecker::always(PrOpenState::Open);
    let fix_title = "Fix wait_scale_tests board_steps regression on main";
    let review_exec = start_execution_for(&db, &pr_root.id, ExecutionKind::PrReview);
    let proposal =
        submit_staged_followup_proposal(&db, &review_exec, &pr_root.id, "fu-would-cycle", fix_title, Some(true));

    let ci_fix_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(pr_root.id.clone())
                .description("Fix CI failure")
                .created_via(format!("{}rem_cycle", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                .build(),
            &open_checker,
        )
        .unwrap();
    ask(
        &db,
        &ci_fix_rev,
        &OperatorQuestion {
            text: format!("Create prerequisite task '{fix_title}'? This task will wait for it."),
            answer_type: OperatorAnswerType::CreatePrerequisiteTask {
                name: fix_title.to_owned(),
                brief: "Cap board-rendering SQLite steps on main.".to_owned(),
                existing_id: None,
                existing_pr: None,
                file_count_bypass: None,
                option_labels: None,
            },
            explanation: "Context:\nMain has a deterministic step-count regression blocking CI.\nYes:\nCreate and wait for the main fix.\nNo:\nRedispatch without creating it.\nRecommendation:\nYes.".to_owned(),
        },
    );

    let binding = claim_followup_event(&db, &pr_root.id, "tok-cycle-guard");
    let outcome = db
        .triage_followup_proposal(
            &binding,
            &proposal.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                shape: crate::tests::small_followup_shape(),
                overrides: boss_protocol::FollowupMemberOverride::builder()
                    .depends_on_origin(true)
                    .build(),
                reason: Some("Accepted fix chore".to_owned()),
            },
        )
        .unwrap();
    let created_fix_id = outcome.created_task_id.unwrap();

    // Edge must be skipped so the main fix does NOT depend on the PR whose CI fix needs it.
    assert!(
        prerequisite_ids(&db, &created_fix_id).is_empty(),
        "would-be cycle with CI-fix prerequisite blocker must skip the origin blocks edge"
    );
    assert_eq!(task(&db, &created_fix_id).status, TaskStatus::Todo);

    // Durable audit entry recorded in `task_status_audit` (`list_task_field_audit`),
    // `worker_proposals.decision_reason`, and `gatekeeper_actions.detail_json`.
    let audit_rows: Vec<_> = db
        .list_task_field_audit(&created_fix_id)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == crate::RECONCILIATION_PROPERTY)
        .collect();
    assert_eq!(
        audit_rows.len(),
        1,
        "expected reconciliation audit entry: {audit_rows:?}"
    );
    assert_eq!(
        audit_rows[0].basis,
        crate::attentions::FOLLOWUP_ORIGIN_CYCLE_SKIPPED_BASIS
    );
    let audit_detail = audit_rows[0].detail.as_deref().unwrap_or_default();
    assert!(
        audit_detail.contains(&pr_root.id) && audit_detail.contains(&ci_fix_rev.id),
        "audit detail must identify the originating item and CI-fix blocker: {audit_detail}"
    );

    let decided_proposals = db
        .list_worker_proposals(None, Some(&pr_root.id), None, None, None)
        .unwrap();
    let decided_reason = decided_proposals[0].decision_reason.as_deref().unwrap_or_default();
    assert!(
        decided_reason.contains("Skipped blocks dependency edge"),
        "proposal decision_reason must record skipped cycle edge: {decided_reason}"
    );
    let gk_action = &outcome.detail.actions[0];
    let gk_detail: serde_json::Value = serde_json::from_str(&gk_action.detail_json).unwrap();
    assert!(
        gk_detail["origin_dependency_skipped"]
            .as_str()
            .is_some_and(|s| s.contains(&ci_fix_rev.id)),
        "gatekeeper action detail must record skipped origin dependency: {gk_detail}"
    );

    // Approving the CI-fix revision's prerequisite question now links cleanly to `created_fix_id`
    // without creating a cycle or a duplicate task.
    db.answer_operator_question(&ci_fix_rev.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert!(prerequisite_ids(&db, &ci_fix_rev.id).contains(&created_fix_id));

    // Case 2: Existing `blocks` dependency edge from the CI-fix revision to an existing blocker
    // chore, and human batch-accept actions a follow-up referencing that blocker with
    // `proposed_depends_on_origin = true`.
    let db2 = WorkDb::open(temp_db_path("followup-cycle-existing-blocks-edge")).unwrap();
    let product2 = create_test_product(&db2);
    let pr_root2 = origin_task(&db2, &product2.id, "Second PR blocked on main fix");
    set_state(
        &db2,
        &pr_root2.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/4839"),
    );
    let ci_fix2 = db2
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(pr_root2.id.clone())
                .description("CI fix waiting on existing main fix")
                .created_via(format!("{}rem_2", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                .build(),
            &open_checker,
        )
        .unwrap();
    let existing_blocker = origin_task(&db2, &product2.id, "Repair main SQLite step cap");
    add_edge(&db2, &ci_fix2.id, &existing_blocker.id);

    let (attn, _) = db2
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&pr_root2.id)
                .source_kind("task_transcript")
                .source_task_id(&pr_root2.id)
                .proposed_name("Follow-up for main SQLite step cap")
                .proposed_description("Fix main regression")
                .proposed_depends_on_origin(true)
                .build(),
        )
        .unwrap();
    db2.connect()
        .unwrap()
        .execute(
            "UPDATE attentions SET linked_work_item_id = ?2 WHERE id = ?1",
            rusqlite::params![attn.id, existing_blocker.id],
        )
        .unwrap();
    let group2 = db2.answer_attention(&attn.id, None, false, false).unwrap();
    let created2 = &db2
        .action_attention_group(&group2.id, false, &Default::default(), &open_checker)
        .unwrap()
        .produced_work_item_ids[0];
    assert!(
        prerequisite_ids(&db2, created2).is_empty(),
        "edge must be skipped when linked blocker already blocks the originating PR's CI-fix revision"
    );
    let audit_rows2: Vec<_> = db2
        .list_task_field_audit(created2)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == crate::RECONCILIATION_PROPERTY)
        .collect();
    assert_eq!(audit_rows2.len(), 1);
    assert_eq!(
        audit_rows2[0].basis,
        crate::attentions::FOLLOWUP_ORIGIN_CYCLE_SKIPPED_BASIS
    );
    assert!(
        audit_rows2[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains(&existing_blocker.id)),
        "audit entry must name the existing blocker: {:?}",
        audit_rows2[0].detail
    );
}

fn action_with_selective_origin_gating(db: &WorkDb, group_id: &str, selective_origin_gating: bool) -> String {
    db.action_attention_group_with_options(
        group_id,
        &Default::default(),
        &FakePrStateChecker::always(PrOpenState::Open),
        crate::attentions::ActionAttentionGroupOptions {
            skip_unanswered: false,
            actor: boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            provenance: None,
            selective_origin_gating,
        },
    )
    .unwrap()
    .produced_work_item_ids[0]
        .clone()
}

/// An in-review origin with an open PR and a CI-fix revision parked on an open
/// `CreatePrerequisiteTask` question naming `fix_title`: the blocking-chain
/// cycle the guard must suppress while the kill switch is on.
fn origin_with_ci_fix_prerequisite_question(db_name: &str, fix_title: &str) -> (WorkDb, String, String, String) {
    let db = WorkDb::open(temp_db_path(db_name)).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Unfinished origin");
    set_state(
        &db,
        &origin.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/4850"),
    );
    let ci_fix_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(origin.id.clone())
                .description("Fix CI failure")
                .created_via(format!("{}kill_switch", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    ask(
        &db,
        &ci_fix_rev,
        &OperatorQuestion {
            text: format!("Create prerequisite task '{fix_title}'? This task will wait for it."),
            answer_type: OperatorAnswerType::CreatePrerequisiteTask {
                name: fix_title.to_owned(),
                brief: "Cap board-rendering SQLite steps on main.".to_owned(),
                existing_id: None,
                existing_pr: None,
                file_count_bypass: None,
                option_labels: None,
            },
            explanation: "Context:\nMain has a deterministic step-count regression blocking CI.\nYes:\nCreate and wait for the main fix.\nNo:\nRedispatch without creating it.\nRecommendation:\nYes.".to_owned(),
        },
    );
    let (attn, _) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&origin.id)
                .source_kind("task_transcript")
                .source_task_id(&origin.id)
                .proposed_name(fix_title)
                .proposed_description("Legacy fallback check")
                .proposed_depends_on_origin(true)
                .build(),
        )
        .unwrap();
    let group = db.answer_attention(&attn.id, None, false, false).unwrap();
    (db, group.id, origin.id, ci_fix_rev.id)
}

#[test]
fn selective_followup_origin_gating_kill_switch_restores_legacy_unconditional_edge() {
    let db = WorkDb::open(temp_db_path("followup-origin-gating-kill-switch")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Unfinished origin");
    set_state(
        &db,
        &origin.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/4850"),
    );

    let (attn, _) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&origin.id)
                .source_kind("task_transcript")
                .source_task_id(&origin.id)
                .proposed_name("Unspecified origin dependency followup")
                .proposed_description("Legacy fallback check")
                .build(),
        )
        .unwrap();
    let group = db.answer_attention(&attn.id, None, false, false).unwrap();
    let created = action_with_selective_origin_gating(&db, &group.id, false);
    assert_eq!(prerequisite_ids(&db, &created), vec![origin.id]);

    // With a matching blocker, flag on must skip and audit the edge while
    // flag off must restore the legacy unconditional insertion path.
    let fix_title = "Unspecified origin dependency followup";
    let (db_on, group_on, _origin_on, ci_fix_rev_on) =
        origin_with_ci_fix_prerequisite_question("followup-origin-gating-kill-switch-cycle-on", fix_title);
    let created_on = action_with_selective_origin_gating(&db_on, &group_on, true);
    assert!(
        prerequisite_ids(&db_on, &created_on).is_empty(),
        "flag on must suppress the edge that would close the blocking-chain cycle"
    );
    let audit_rows: Vec<_> = db_on
        .list_task_field_audit(&created_on)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == crate::RECONCILIATION_PROPERTY)
        .collect();
    assert_eq!(
        audit_rows.len(),
        1,
        "flag on must audit the skipped edge: {audit_rows:?}"
    );
    assert_eq!(
        audit_rows[0].basis,
        crate::attentions::FOLLOWUP_ORIGIN_CYCLE_SKIPPED_BASIS
    );
    assert!(
        audit_rows[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains(&ci_fix_rev_on)),
        "audit detail must name the CI-fix blocker: {:?}",
        audit_rows[0].detail
    );

    let (db_off, group_off, origin_off, _ci_fix_rev_off) =
        origin_with_ci_fix_prerequisite_question("followup-origin-gating-kill-switch-cycle-off", fix_title);
    let created_off = action_with_selective_origin_gating(&db_off, &group_off, false);
    assert_eq!(
        prerequisite_ids(&db_off, &created_off),
        vec![origin_off],
        "flag off must restore the legacy unconditional origin edge"
    );
    assert!(
        db_off
            .list_task_field_audit(&created_off)
            .unwrap()
            .into_iter()
            .all(|row| row.property != crate::RECONCILIATION_PROPERTY),
        "flag off must not run the cycle guard or write its audit row"
    );
}

#[test]
fn cycle_guard_treats_unresolvable_explicit_prerequisite_as_non_matching() {
    let db = WorkDb::open(temp_db_path("followup-cycle-stale-explicit-prereq")).unwrap();
    let product = create_test_product(&db);
    let origin = origin_task(&db, &product.id, "Unfinished origin");
    set_state(
        &db,
        &origin.id,
        "in_review",
        Some("https://github.com/spinyfin/mono/pull/4851"),
    );
    let finished = origin_task(&db, &product.id, "Finished prerequisite");
    set_state(&db, &finished.id, "done", None);

    // A stored CreatePrerequisiteTask question whose explicit existing_id has
    // since finished. Ingress would normally rewrite such a question; this
    // simulates a row that did not go through that rewrite.
    let ci_fix_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(origin.id.clone())
                .description("Fix CI failure")
                .created_via(format!("{}stale_ref", boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    ask(
        &db,
        &ci_fix_rev,
        &OperatorQuestion {
            text: "Create prerequisite task 'Unrelated prerequisite'?".to_owned(),
            answer_type: OperatorAnswerType::CreatePrerequisiteTask {
                name: "Unrelated prerequisite".to_owned(),
                brief: "Already finished elsewhere.".to_owned(),
                existing_id: Some(finished.id.clone()),
                existing_pr: None,
                file_count_bypass: None,
                option_labels: None,
            },
            explanation: "Context:\nThe named prerequisite already finished.\nYes:\nContinue without waiting.\nNo:\nKeep waiting.\nRecommendation:\nYes.".to_owned(),
        },
    );

    let (attn, _) = db
        .create_attention(
            CreateAttentionInput::builder()
                .kind("followup")
                .association_task_id(&origin.id)
                .source_kind("task_transcript")
                .source_task_id(&origin.id)
                .proposed_name("Follow-up after stale reference")
                .proposed_description("do the thing")
                .proposed_depends_on_origin(true)
                .build(),
        )
        .unwrap();
    let group = db.answer_attention(&attn.id, None, false, false).unwrap();
    let created = &db
        .action_attention_group(
            &group.id,
            false,
            &Default::default(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap()
        .produced_work_item_ids[0];
    assert_eq!(
        prerequisite_ids(&db, created),
        vec![origin.id],
        "a stale explicit prerequisite reference must be non-matching, not abort acceptance"
    );
}
