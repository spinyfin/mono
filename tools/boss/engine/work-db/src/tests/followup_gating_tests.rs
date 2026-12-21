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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("followup-gating-no-pr")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("followup-gating-open-pr")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("followup-gating-merged")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("followup-gating-origin-helper")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("followup-gating-revision")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("edge-closes-question")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("edge-done-prereq")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("edge-other-prereq")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("edge-other-kind")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("deferred-scope-in-review")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("deferred-scope-done")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("deferred-scope-revision")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("scope-gate-in-review")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("scope-gate-merged")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("scope-gate-in-scope-revision")).unwrap();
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
        let db = crate::test_support::open_with_cached_schema(temp_db_path("edge-before-completion")).unwrap();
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
        let db = crate::test_support::open_with_cached_schema(temp_db_path("edge-linked-waiter")).unwrap();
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
    let db = crate::test_support::open_with_cached_schema(temp_db_path("cli-add-dep-actors")).unwrap();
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
