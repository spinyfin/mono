use super::*;
use boss_protocol::{
    OperatorAnswer, OperatorAnswerType, OperatorQuestionStatus, ProposalKind, ProposalState, TaskStatus,
};

struct StubOpenPrChecker;

impl PrStateChecker for StubOpenPrChecker {
    fn check(&self, _pr_url: &str) -> Result<PrOpenState> {
        Ok(PrOpenState::Open)
    }
}

fn setup_chore_with_execution(db: &WorkDb, name: &str) -> (String, String, String) {
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Test Product")
                .repo_remote_url("https://github.com/owner/repo.git")
                .build(),
        )
        .unwrap();
    let chore = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name(name)
                .description("Publish 102 verified comparison items.")
                .build(),
        )
        .unwrap();
    let exec = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Running)
                .repo_remote_url("https://github.com/owner/repo.git")
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &chore.id,
        boss_protocol::WorkItemPatch::builder().status("active").build(),
    )
    .unwrap();
    (product.id, chore.id, exec.id)
}

fn submit_deferral(
    db: &WorkDb,
    execution_id: &str,
    work_item_id: &str,
    summary: &str,
    reason: &str,
    key: &str,
    flags: ProposalApplyFlags,
) -> SubmitWorkerProposalOutcome {
    let payload = serde_json::json!({
        "summary": summary,
        "reason": reason,
    })
    .to_string();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id,
            work_item_id,
            kind: ProposalKind::DeferredScope,
            payload_json: &payload,
            idempotency_key: key,
        },
        flags,
    )
    .unwrap()
    .expect("deferred_scope proposal must apply")
}

fn get_chore(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        boss_protocol::WorkItem::Chore(task) => task,
        other => panic!("expected chore/task for {id}, got {other:?}"),
    }
}

fn set_execution_status(db: &WorkDb, execution_id: &str, status: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = ?2 WHERE id = ?1",
            params![execution_id, status],
        )
        .unwrap();
}

fn deferred_scope_followups(db: &WorkDb, product_id: &str) -> Vec<Task> {
    db.list_tasks(product_id, None, None, false)
        .unwrap()
        .into_iter()
        .filter(|task| {
            task.created_via
                .starts_with(boss_protocol::CREATED_VIA_DEFERRED_SCOPE_PREFIX)
        })
        .collect()
}

// ---- pure detection tests ----

#[test]
fn detects_major_count_patterns() {
    for (summary, expected_deferred, expected_target) in [
        ("97 of 102 comparison slots remain unfilled", 97, 102),
        ("97/102 items deferred", 97, 102),
        ("97 / 102 items deferred", 97, 102),
        ("97 remaining of 102", 97, 102),
        ("97 items remaining of 102", 97, 102),
        ("97 out of 102 slots", 97, 102),
        ("97 of the 102 slots", 97, 102),
        ("52 of 102 items", 52, 102),
        ("102 of 102 items", 102, 102),
    ] {
        let detected = detect_major_deferral(summary, "batch limit").unwrap_or_else(|| {
            panic!("expected major deferral for `{summary}`");
        });
        assert_eq!(
            detected.counts,
            Some(DeferredCounts {
                deferred: expected_deferred,
                target: expected_target,
            }),
            "wrong counts for `{summary}`"
        );
        assert!(!detected.requirement_revised);
    }
}

#[test]
fn minor_and_fifty_percent_counts_are_not_major() {
    for summary in [
        "5 of 102 items",
        "5/102 remaining",
        "5 remaining of 102",
        "51 of 102 items",
        "60 of 120 items",
        "0 of 102 items",
    ] {
        assert!(
            detect_major_deferral(summary, "minor follow-up").is_none(),
            "`{summary}` should stay minor (<= 50%)"
        );
    }
}

#[test]
fn detects_requirement_revised_or_reduced_in_summary_or_reason() {
    for (summary, reason) in [
        ("requirement revised", "reduced scope for first batch"),
        ("remaining items", "revises the two-per-skill coverage requirement"),
        ("remaining items", "target was reduced from 102 to 5"),
        ("reduced the deliverable count", "kept batch small"),
        ("lowered the coverage requirement", "time boxed"),
    ] {
        let detected = detect_major_deferral(summary, reason).unwrap_or_else(|| {
            panic!("expected requirement_revised detection for summary=`{summary}` reason=`{reason}`");
        });
        assert!(detected.requirement_revised);
    }
}

#[test]
fn unparseable_prose_and_dates_fall_back_to_existing_behaviour() {
    for (summary, reason) in [
        ("notifications wiring", "needs new data plumbing, not just wiring"),
        ("third data source", "out of scope for this wiring-only change"),
        ("cleanup from 2026/12/12", "follow up after 12/12/2026"),
        ("fix src/97/102 path", "code paths in v2/3"),
        ("deferring 97 items", "no target total stated"),
        ("invalid 102 of 97", "inverted ratio"),
        ("date 09/10 check", "leading zero date fragment"),
    ] {
        assert!(
            detect_major_deferral(summary, reason).is_none(),
            "unexpected major detection for summary=`{summary}` reason=`{reason}`"
        );
    }
}

#[test]
fn mixed_shipped_and_remaining_prefers_remaining_count() {
    let detected = detect_major_deferral("shipped 5 of 102; 97 of 102 remaining", "batch size").unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        })
    );
}

#[test]
fn built_owner_question_is_plain_language_with_exact_choices_and_no_internal_ids() {
    let short_id = format!("{}{}", 'T', 420);
    let summary = format!("97 of 102 comparison slots remain unfilled on task_abc exec_123 {short_id}");
    let reason = "batch revises the two-per-skill coverage requirement for prp_999";
    let detection = detect_major_deferral(&summary, reason).unwrap();
    let question = build_owner_question(&summary, reason, &detection);
    question.answer_type.validate_for_creation().unwrap();
    question.validate_no_cli_instructions().unwrap();

    assert!(question.text.contains("102"), "asked M missing: {}", question.text);
    assert!(question.text.contains("5"), "shipped M-N missing: {}", question.text);
    assert!(question.text.contains("97"), "deferred N missing: {}", question.text);

    for forbidden in ["task_abc", "exec_123", short_id.as_str(), "prp_999"] {
        assert!(
            !question.text.contains(forbidden) && !question.explanation.contains(forbidden),
            "internal id `{forbidden}` leaked into owner question"
        );
    }

    let OperatorAnswerType::MultipleChoice { choices, .. } = &question.answer_type else {
        panic!("expected MultipleChoice");
    };
    assert_eq!(
        choices,
        &vec![
            CHOICE_DO_THE_REST.to_owned(),
            CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
            CHOICE_ACCEPT_PERMANENTLY.to_owned(),
        ]
    );
}

// ---- WorkDb intake and routing tests ----

#[test]
fn major_deferral_97_of_102_routes_to_owner_question_without_followup() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");

    let outcome = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "major-97-of-102",
        ProposalApplyFlags::default(),
    );

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let question_id = outcome
        .proposal
        .applied_ref
        .as_deref()
        .expect("applied_ref should point to owner question");
    assert!(question_id.starts_with("oq_"), "expected oq_ ref, got {question_id}");
    assert!(
        deferred_scope_followups(&db, &product_id).is_empty(),
        "major deferral must not auto-create a follow-up"
    );

    let task = get_chore(&db, &chore_id);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let projected = task
        .operator_question
        .expect("originating item must carry the projected owner question");
    assert_eq!(projected.id, question_id);
    assert!(projected.text.contains("102") && projected.text.contains("5") && projected.text.contains("97"));
    assert!(projected.explanation.contains("batch size limit"));
}

#[test]
fn minor_deferral_5_of_102_creates_followup_as_today() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");

    let outcome = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "5 of 102 comparison slots remain unfilled",
        "waiting on external verification",
        "minor-5-of-102",
        ProposalApplyFlags::default(),
    );

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let followups = deferred_scope_followups(&db, &product_id);
    assert_eq!(followups.len(), 1, "minor deferral must auto-create one follow-up");
    assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(followups[0].id.as_str()));
    assert!(db.list_operator_questions(&chore_id).unwrap().is_empty());
    assert_eq!(get_chore(&db, &chore_id).status, TaskStatus::Active);
}

#[test]
fn requirement_revised_routes_to_owner_question_without_followup() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Two-per-skill coverage");

    let outcome = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "remaining comparison slots",
        "requirement revised to one-per-skill for initial batch",
        "req-revised",
        ProposalApplyFlags::default(),
    );

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    assert!(
        outcome
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(|r| r.starts_with("oq_"))
    );
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    let questions = db.list_operator_questions(&chore_id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, OperatorQuestionStatus::Open);
}

#[test]
fn unparseable_deferral_keeps_existing_followup_behaviour() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Wire notifications");

    let outcome = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "wiring for the third data source",
        "needs a new ingestion pipeline",
        "unparseable",
        ProposalApplyFlags::default(),
    );

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    assert_eq!(deferred_scope_followups(&db, &product_id).len(), 1);
    assert!(db.list_operator_questions(&chore_id).unwrap().is_empty());
}

#[test]
fn kill_switch_off_restores_automatic_followup_for_major_deferral() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");

    let outcome = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "requirement revised",
        "flag-off",
        ProposalApplyFlags::default().with_major_deferred_scope_owner_gate(false),
    );

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    let followups = deferred_scope_followups(&db, &product_id);
    assert_eq!(followups.len(), 1, "flag OFF must restore automatic follow-up creation");
    assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(followups[0].id.as_str()));
    assert!(db.list_operator_questions(&chore_id).unwrap().is_empty());
}

#[test]
fn revision_major_deferral_routes_question_to_originating_item() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, origin_id, origin_exec_id) = setup_chore_with_execution(&db, "Publish 102 comparisons");
    let pr_url = "https://github.com/owner/repo/pull/501";
    db.record_worker_pr_completion(
        &origin_exec_id,
        pr_url,
        None,
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .unwrap();

    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(origin_id.clone())
                .name("Expand comparison batch")
                .description("Add remaining items")
                .build(),
            &StubOpenPrChecker,
        )
        .unwrap();
    let rev_exec = db.latest_execution_for_work_item(&revision.id).unwrap().unwrap();
    set_execution_status(&db, &rev_exec.id, "running");

    let outcome = submit_deferral(
        &db,
        &rev_exec.id,
        &revision.id,
        "90 of 102 comparison slots remain unfilled",
        "split batch",
        "rev-major",
        ProposalApplyFlags::default(),
    );

    assert!(
        outcome
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(|r| r.starts_with("oq_"))
    );
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    assert!(
        db.list_operator_questions(&revision.id).unwrap().is_empty(),
        "question must live on the originating item, not the revision"
    );
    let origin_questions = db.list_operator_questions(&origin_id).unwrap();
    assert_eq!(origin_questions.len(), 1);
    assert_eq!(origin_questions[0].status, OperatorQuestionStatus::Open);
    assert_eq!(get_chore(&db, &origin_id).status, TaskStatus::Blocked);
}

#[test]
fn pr_completion_preserves_open_major_deferred_scope_question_while_binding_pr() {
    let db = WorkDb::open_in_memory().unwrap();
    let (_, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");

    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch limit",
        "major-before-pr",
        ProposalApplyFlags::default(),
    );

    let pr_url = "https://github.com/owner/repo/pull/601";
    db.record_worker_pr_completion(&exec_id, pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
        .unwrap();

    let task = get_chore(&db, &chore_id);
    assert_eq!(task.pr_url.as_deref(), Some(pr_url));
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(
        task.operator_question.is_some(),
        "PR delivery must not withdraw the owner's major deferred-scope question"
    );
    assert!(db.has_open_major_deferred_scope_question(&chore_id).unwrap());
}

// ---- Owner answer behaviour tests ----

#[test]
fn owner_choice_do_the_rest_with_bound_pr_creates_continuation_revision() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch limit",
        "do-rest-pr",
        ProposalApplyFlags::default(),
    );
    let pr_url = "https://github.com/owner/repo/pull/602";
    db.record_worker_pr_completion(&exec_id, pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
        .unwrap();

    let outcome = db
        .answer_operator_question_with(
            &chore_id,
            OperatorAnswer::MultipleChoice {
                value: CHOICE_DO_THE_REST.to_owned(),
            },
            &StubOpenPrChecker,
        )
        .unwrap();

    assert!(outcome.minted_execution);
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    let origin = get_chore(&db, &chore_id);
    assert_eq!(origin.status, TaskStatus::InReview);
    assert!(origin.operator_question.is_none());
    assert!(!db.has_open_major_deferred_scope_question(&chore_id).unwrap());

    let revisions: Vec<Task> = db
        .list_tasks(&product_id, None, None, false)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == boss_protocol::TaskKind::Revision && t.parent_task_id.as_deref() == Some(&chore_id))
        .collect();
    assert_eq!(revisions.len(), 1, "must create a continuation revision on the PR");
    assert!(revisions[0].autostart);
    assert!(
        revisions[0]
            .description
            .contains("97 of 102 comparison slots remain unfilled")
    );
    let rev_exec = db.latest_execution_for_work_item(&revisions[0].id).unwrap().unwrap();
    assert_eq!(rev_exec.status, boss_protocol::ExecutionStatus::Ready);
}

#[test]
fn owner_choice_do_the_rest_without_pr_restarts_originating_item() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch limit",
        "do-rest-no-pr",
        ProposalApplyFlags::default(),
    );
    // Simulate the prior execution having finished without opening a PR yet.
    set_execution_status(&db, &exec_id, "cancelled");

    let outcome = db
        .answer_operator_question_with(
            &chore_id,
            OperatorAnswer::MultipleChoice {
                value: CHOICE_DO_THE_REST.to_owned(),
            },
            &StubOpenPrChecker,
        )
        .unwrap();

    assert!(outcome.minted_execution);
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    let origin = get_chore(&db, &chore_id);
    assert_eq!(origin.status, TaskStatus::Todo);
    assert!(origin.autostart);
    assert!(origin.description.contains(CHOICE_DO_THE_REST));
    let latest = db.latest_execution_for_work_item(&chore_id).unwrap().unwrap();
    assert_ne!(latest.id, exec_id);
    assert_eq!(latest.status, boss_protocol::ExecutionStatus::Ready);
}

#[test]
fn owner_choice_ship_and_followup_files_followup_and_unblocks_pr() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch limit",
        "ship-followup",
        ProposalApplyFlags::default(),
    );
    let pr_url = "https://github.com/owner/repo/pull/603";
    db.record_worker_pr_completion(&exec_id, pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
        .unwrap();

    let outcome = db
        .answer_operator_question_with(
            &chore_id,
            OperatorAnswer::MultipleChoice {
                value: CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
            },
            &StubOpenPrChecker,
        )
        .unwrap();

    assert!(!outcome.minted_execution);
    let followups = deferred_scope_followups(&db, &product_id);
    assert_eq!(followups.len(), 1, "ship-and-followup must file the follow-up");
    assert!(
        followups[0]
            .description
            .contains("97 of 102 comparison slots remain unfilled")
    );
    let origin = get_chore(&db, &chore_id);
    assert_eq!(origin.status, TaskStatus::InReview);
    assert!(origin.operator_question.is_none());
}

#[test]
fn owner_choice_accept_permanently_creates_no_followup_and_unblocks_pr() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch limit",
        "accept-perm",
        ProposalApplyFlags::default(),
    );
    let pr_url = "https://github.com/owner/repo/pull/604";
    db.record_worker_pr_completion(&exec_id, pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
        .unwrap();

    let outcome = db
        .answer_operator_question_with(
            &chore_id,
            OperatorAnswer::MultipleChoice {
                value: CHOICE_ACCEPT_PERMANENTLY.to_owned(),
            },
            &StubOpenPrChecker,
        )
        .unwrap();

    assert!(!outcome.minted_execution);
    assert!(
        deferred_scope_followups(&db, &product_id).is_empty(),
        "accepting reduced scope permanently must not create a follow-up"
    );
    let origin = get_chore(&db, &chore_id);
    assert_eq!(origin.status, TaskStatus::InReview);
    assert!(origin.description.contains("Reduced scope permanently accepted"));
    assert!(origin.operator_question.is_none());
}

#[test]
fn non_owner_cannot_answer_major_deferred_scope_decision() {
    let db = WorkDb::open_in_memory().unwrap();
    let (_, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch limit",
        "non-owner",
        ProposalApplyFlags::default(),
    );

    let err = db
        .answer_operator_question_from(
            &chore_id,
            OperatorAnswer::MultipleChoice {
                value: CHOICE_ACCEPT_PERMANENTLY.to_owned(),
            },
            &StubOpenPrChecker,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            false,
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("only the owner"),
        "expected owner-only refusal, got: {err:#}"
    );
}
