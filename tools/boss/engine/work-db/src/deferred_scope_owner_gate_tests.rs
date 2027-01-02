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
        "category": "later",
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
                || task
                    .created_via
                    .starts_with(boss_protocol::CREATED_VIA_CANDIDATE_PREFIX)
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
fn shipped_only_ratio_converts_to_deferred_remainder() {
    let detected = detect_major_deferral("shipped 5 of 102", "batch size").unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        })
    );
    assert!(
        detect_major_deferral("shipped 97 of 102", "batch size").is_none(),
        "shipping 97 of 102 leaves 5 deferred, which is minor"
    );
}

#[test]
fn shipped_summary_does_not_hide_remaining_count_in_reason() {
    let detected = detect_major_deferral("shipped 5 of 102", "97 remaining of 102").unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        })
    );
}

#[test]
fn shipped_only_slash_count_with_only_is_tagged_as_shipped() {
    assert!(
        detect_major_deferral("shipped only 97/102", "batch size").is_none(),
        "shipped only 97/102 is 5 deferred, which is minor"
    );
    let detected = detect_major_deferral("shipped only 5/102", "batch size").unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        })
    );
}

#[test]
fn shipped_verb_after_the_ratio_inverts_to_the_remainder() {
    let detected = detect_major_deferral("5 of 102 shipped", "batch size").unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        })
    );
    assert!(
        detect_major_deferral("97 of 102 shipped", "batch size").is_none(),
        "97 of 102 shipped leaves 5 deferred, which is minor"
    );
    let slash = detect_major_deferral("5/102 shipped", "batch size").unwrap();
    assert_eq!(
        slash.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        })
    );
}

#[test]
fn shipped_the_first_n_of_m_inverts_to_the_remainder() {
    let detected = detect_major_deferral("shipped the first 5 of 102", "batch size").unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        })
    );
}

#[test]
fn attributive_or_negated_shipped_words_do_not_retag_a_remainder_ratio() {
    for summary in [
        "97 of 102 verified comparison slots remain unfilled",
        "97/102 verified comparison slots remain unfilled",
        "97 of 102 verified comparison items remain",
        "97/102 verified comparison items remain",
        "deferred 97 of 102 verified comparisons",
        "deferred 97/102 verified comparisons",
        "97 of 102 comparisons were not published",
        "97/102 comparisons were not published",
    ] {
        let detected = detect_major_deferral(summary, "batch limit").unwrap_or_else(|| {
            panic!("expected major deferral for `{summary}`");
        });
        assert_eq!(
            detected.counts,
            Some(DeferredCounts {
                deferred: 97,
                target: 102,
            }),
            "wrong counts for `{summary}`"
        );
    }
}

#[test]
fn shipped_ratio_then_deferred_conjunct_inverts_the_shipped_count() {
    for summary in ["shipped 5 of 102 and deferred 97", "shipped 5/102 and deferred 97"] {
        let detected = detect_major_deferral(summary, "batch size").unwrap_or_else(|| {
            panic!("expected major deferral for `{summary}`");
        });
        assert_eq!(
            detected.counts,
            Some(DeferredCounts {
                deferred: 97,
                target: 102,
            }),
            "wrong counts for `{summary}`"
        );
    }
}

#[test]
fn thousands_separator_is_not_a_clause_split() {
    assert!(
        detect_major_deferral("1 of 1,200 deferred", "batch size").is_none(),
        "1 of 1,200 is a minor remainder, not 1 of 1"
    );
    let detected = detect_major_deferral("1,100 of 1,200 deferred", "batch size").unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 1100,
            target: 1200,
        })
    );
    let slash = detect_major_deferral("1,100/1,200 deferred", "batch size").unwrap();
    assert_eq!(
        slash.counts,
        Some(DeferredCounts {
            deferred: 1100,
            target: 1200,
        })
    );
}

#[test]
fn remainder_lookaround_stops_at_clause_punctuation() {
    let detected = detect_major_deferral(
        "5 of 102 skills published; the remaining slots are unfilled",
        "batch size",
    )
    .unwrap();
    assert_eq!(
        detected.counts,
        Some(DeferredCounts {
            deferred: 97,
            target: 102,
        }),
        "a later clause's remainder wording must not retag a shipped ratio"
    );
}

#[test]
fn conflicting_shipped_and_remainder_in_one_clause_is_unparseable() {
    assert!(
        detect_major_deferral("5 of 102 remaining shipped", "batch size").is_none(),
        "both directions in the same clause must not guess"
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
fn minor_deferral_5_of_102_stores_candidate() {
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
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    let candidates = db.list_candidates(&product_id).unwrap();
    assert_eq!(candidates.len(), 1, "minor deferral must store one candidate");
    assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(candidates[0].id.as_str()));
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
fn unparseable_deferral_stores_candidate() {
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
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    assert_eq!(db.list_candidates(&product_id).unwrap().len(), 1);
    assert!(db.list_operator_questions(&chore_id).unwrap().is_empty());
}

#[test]
fn kill_switch_off_routes_major_deferral_to_candidate() {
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
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    let candidates = db.list_candidates(&product_id).unwrap();
    assert_eq!(candidates.len(), 1, "flag OFF must route major deferral to a candidate");
    assert_eq!(outcome.proposal.applied_ref.as_deref(), Some(candidates[0].id.as_str()));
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

fn insert_unrelated_open_question(db: &WorkDb, chore_id: &str, exec_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, stuck_classification, question_kind)
             VALUES ('oq_other', ?1, ?2, 'prp_other', ?3, 'open', '2026-01-01 00:00:00', 'S8_operator_question', 'worker')",
            params![
                chore_id,
                exec_id,
                r#"{"text":"Continue with the current plan?","answer_type":{"kind":"yes_no"},"explanation":"Context:\nNeed a decision.\nYes:\nContinue.\nNo:\nStop.\nRecommendation:\nContinue."}"#,
            ],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = 'Continue with the current plan?' WHERE id = ?1",
            [chore_id],
        )
        .unwrap();
}

#[test]
fn other_open_question_records_major_deferral_instead_of_auto_filing() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    insert_unrelated_open_question(&db, &chore_id, &exec_id);

    let outcome = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "blocked-by-other-question",
        ProposalApplyFlags::default(),
    );

    assert_eq!(outcome.proposal.state, ProposalState::Applied);
    assert_eq!(
        outcome.proposal.applied_ref.as_deref(),
        Some(crate::deferred_scope_owner_gate::pending_major_deferral_ref(&chore_id).as_str())
    );
    assert!(
        outcome
            .proposal
            .decision_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("already has an open owner question")
                && reason.contains("will be raised when that question closes")),
        "queued declaration must tell the worker to finish, got {:?}",
        outcome.proposal.decision_reason
    );
    assert!(
        deferred_scope_followups(&db, &product_id).is_empty(),
        "a major deferral must not auto-file a follow-up while another question is open"
    );
    let questions = db.list_operator_questions(&chore_id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].question.id, "oq_other");
    assert_eq!(questions[0].status, OperatorQuestionStatus::Open);
}

fn open_major_deferral_after_queued_other_question(db: &WorkDb) -> (String, String, String) {
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(db, "Publish 102 verified comparisons");
    insert_unrelated_open_question(db, &chore_id, &exec_id);
    let outcome = submit_deferral(
        db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "blocked-by-other-question",
        ProposalApplyFlags::default(),
    );
    assert_eq!(
        outcome.proposal.applied_ref.as_deref(),
        Some(crate::deferred_scope_owner_gate::pending_major_deferral_ref(&chore_id).as_str())
    );
    (product_id, chore_id, exec_id)
}

fn assert_queued_major_deferral_was_raised(db: &WorkDb, product_id: &str, chore_id: &str) {
    let raised: Vec<_> = db
        .list_operator_questions(chore_id)
        .unwrap()
        .into_iter()
        .filter(|q| q.status == OperatorQuestionStatus::Open)
        .collect();
    assert_eq!(
        raised.len(),
        1,
        "closing the other question must raise the recorded major deferral"
    );
    assert_ne!(raised[0].question.id, "oq_other");
    assert!(
        raised[0].question.text.contains("102") && raised[0].question.text.contains("97"),
        "raised question must describe the deferred counts: {}",
        raised[0].question.text
    );
    assert!(deferred_scope_followups(db, product_id).is_empty());
}

#[test]
fn dismissing_the_other_question_raises_the_queued_major_deferral() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, _) = open_major_deferral_after_queued_other_question(&db);
    db.dismiss_operator_question_from(&chore_id, None, Some("not this"), "human", None)
        .unwrap();
    assert_queued_major_deferral_was_raised(&db, &product_id, &chore_id);
}

#[test]
fn withdrawing_the_other_question_raises_the_queued_major_deferral() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, _) = open_major_deferral_after_queued_other_question(&db);
    db.update_work_item(
        &chore_id,
        boss_protocol::WorkItemPatch::builder().status("todo").build(),
    )
    .unwrap();
    assert_queued_major_deferral_was_raised(&db, &product_id, &chore_id);
}

#[test]
fn resubmitting_the_same_payload_after_the_other_question_is_answered_raises_the_gate() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    insert_unrelated_open_question(&db, &chore_id, &exec_id);

    let first = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "blocked-by-other-question",
        ProposalApplyFlags::default(),
    );
    assert_eq!(first.proposal.state, ProposalState::Applied);
    assert!(
        first
            .proposal
            .applied_ref
            .as_deref()
            .is_some_and(|r| r.starts_with(crate::deferred_scope_owner_gate::PENDING_MAJOR_DEFERRAL_REF_PREFIX))
    );

    db.answer_operator_question_with(&chore_id, OperatorAnswer::YesNo { value: true }, &StubOpenPrChecker)
        .unwrap();

    let raised: Vec<_> = db
        .list_operator_questions(&chore_id)
        .unwrap()
        .into_iter()
        .filter(|q| q.status == OperatorQuestionStatus::Open)
        .collect();
    assert_eq!(
        raised.len(),
        1,
        "answering the other question must raise the recorded major deferral"
    );
    assert_ne!(raised[0].question.id, "oq_other");
    assert!(
        raised[0].question.text.contains("102") && raised[0].question.text.contains("97"),
        "raised question must describe the deferred counts: {}",
        raised[0].question.text
    );
    assert!(deferred_scope_followups(&db, &product_id).is_empty());

    let replay = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "blocked-by-other-question",
        ProposalApplyFlags::default(),
    );
    assert!(replay.already_submitted);
    assert_eq!(replay.proposal.state, ProposalState::Applied);
    assert_eq!(
        replay.proposal.applied_ref.as_deref(),
        Some(raised[0].question.id.as_str()),
        "the stored proposal must now point at the raised owner question, not a stale refusal"
    );

    let second = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "blocked-by-other-question-retry",
        ProposalApplyFlags::default(),
    );
    assert!(!second.already_submitted);
    assert_eq!(second.proposal.state, ProposalState::Applied);
    assert_eq!(
        second.proposal.applied_ref.as_deref(),
        Some(raised[0].question.id.as_str())
    );
    assert_eq!(
        db.list_operator_questions(&chore_id)
            .unwrap()
            .into_iter()
            .filter(|q| q.status == OperatorQuestionStatus::Open)
            .count(),
        1
    );
}

#[test]
fn second_distinct_major_declaration_merges_instead_of_dropping_the_first() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");

    let first = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "first-major",
        ProposalApplyFlags::default(),
    );
    let first_question = first
        .proposal
        .applied_ref
        .as_deref()
        .expect("first declaration must open a question")
        .to_owned();

    let second = submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "80 of 90 docs remain unwritten",
        "docs were out of the first batch",
        "second-major",
        ProposalApplyFlags::default(),
    );
    assert_eq!(second.proposal.state, ProposalState::Applied);
    assert_eq!(second.proposal.applied_ref.as_deref(), Some(first_question.as_str()));
    assert!(deferred_scope_followups(&db, &product_id).is_empty());

    let questions = db.list_operator_questions(&chore_id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, OperatorQuestionStatus::Open);
    assert!(
        questions[0].question.text.contains("102") || questions[0].question.explanation.contains("97 of 102"),
        "merged question must still describe the first deferral: {} / {}",
        questions[0].question.text,
        questions[0].question.explanation
    );
    assert!(
        questions[0].question.explanation.contains("80 of 90")
            || questions[0].question.explanation.contains("docs remain unwritten"),
        "merged question must describe the second deferral: {}",
        questions[0].question.explanation
    );

    db.record_worker_pr_completion(
        &exec_id,
        "https://github.com/owner/repo/pull/700",
        None,
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .unwrap();
    db.answer_operator_question_with(
        &chore_id,
        OperatorAnswer::MultipleChoice {
            value: CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
        },
        &StubOpenPrChecker,
    )
    .unwrap();

    let followups = deferred_scope_followups(&db, &product_id);
    assert_eq!(
        followups.len(),
        2,
        "shipping a merged decision must file a follow-up for each distinct declaration"
    );
}

#[test]
fn restated_major_declaration_does_not_duplicate_scope() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "restate-1",
        ProposalApplyFlags::default(),
    );
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "still over the batch limit",
        "restate-2",
        ProposalApplyFlags::default(),
    );
    db.record_worker_pr_completion(
        &exec_id,
        "https://github.com/owner/repo/pull/701",
        None,
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .unwrap();
    db.answer_operator_question_with(
        &chore_id,
        OperatorAnswer::MultipleChoice {
            value: CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
        },
        &StubOpenPrChecker,
    )
    .unwrap();
    assert_eq!(deferred_scope_followups(&db, &product_id).len(), 1);
}

#[test]
fn shipping_after_delivery_admits_pre_merge_review() {
    let db = WorkDb::open_in_memory().unwrap();
    let (_, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch limit",
        "ship-after-delivery",
        ProposalApplyFlags::default(),
    );
    let pr_url = "https://github.com/owner/repo/pull/702";
    db.record_worker_pr_completion(&exec_id, pr_url, None, None, WorkerPrCompletionTarget::InReview, None)
        .unwrap();

    db.file_admission_deferred_attention(&chore_id, pr_url).unwrap();
    assert!(
        db.list_tasks_awaiting_pre_merge_review_admission().unwrap().is_empty(),
        "an open major deferred-scope question must hold review admission"
    );
    let held = db
        .list_open_attention_items_of_kind(crate::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
        .unwrap()
        .into_iter()
        .find(|item| item.work_item_id.as_deref() == Some(chore_id.as_str()))
        .expect("open-question hold must file the admission marker");
    assert_eq!(
        held.title,
        crate::review::review_batches::REVIEW_HELD_FOR_DEFERRED_SCOPE_QUESTION_TITLE
    );
    assert!(
        held.body_markdown.contains("deferred-scope question"),
        "open-question hold must not claim the review pool is full; got {}",
        held.body_markdown
    );
    {
        let conn = db.connect().unwrap();
        let holds = crate::unscheduled_wait::review_attention_holds_among(
            &conn,
            &[&chore_id],
            &crate::chain_helpers::chain_roots(&conn, &[&chore_id]).unwrap(),
        )
        .unwrap();
        assert!(
            !holds.capacity.contains(&chore_id),
            "an open deferred-scope question must not classify as a review-pool capacity hold"
        );
    }

    db.answer_operator_question_with(
        &chore_id,
        OperatorAnswer::MultipleChoice {
            value: CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
        },
        &StubOpenPrChecker,
    )
    .unwrap();

    let origin = get_chore(&db, &chore_id);
    assert_eq!(origin.status, TaskStatus::InReview);
    let deferred = db.list_tasks_awaiting_pre_merge_review_admission().unwrap();
    assert_eq!(
        deferred.iter().map(|row| row.task_id.as_str()).collect::<Vec<_>>(),
        vec![chore_id.as_str()],
        "shipping after delivery must leave a persisted review obligation the sweep can admit"
    );
    let markers = db
        .list_open_attention_items_of_kind(crate::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)
        .unwrap();
    let shipped = markers
        .iter()
        .find(|item| item.work_item_id.as_deref() == Some(chore_id.as_str()))
        .expect("shipping must persist the review-admission-deferred marker");
    assert_eq!(
        shipped.title,
        crate::review::review_batches::REVIEW_POOL_SLOT_ATTENTION_TITLE,
        "after the owner answers, the marker must not keep claiming the question is open"
    );
}

#[test]
fn queued_major_deferral_reraise_preserves_canonical_marker_with_sanitized_fields_and_finding() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    insert_unrelated_open_question(&db, &chore_id, &exec_id);

    // Historical queued rows stored summary/reason/finding only. Decode that
    // shape so later optional payload fields do not break this fixture.
    let payload: boss_protocol::DeferredScopeProposalPayload = serde_json::from_value(serde_json::json!({
        "finding": "F-42 \"scope\"\ncheck",
        "summary": "97 of 102 \"comparison\"\n\tslots remain unfilled",
        "reason": "batch \"size\"\nlimit   reached",
    }))
    .expect("historical summary/reason/finding JSON must decode");
    let expected_marker = payload.marker_line();
    let payload_json = serde_json::to_string(&payload).unwrap();
    let pending_ref = crate::deferred_scope_owner_gate::pending_major_deferral_ref(&chore_id);
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO worker_proposals
             (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, applied_ref, created_at)
             VALUES (?1, ?2, ?3, 'deferred_scope', ?4, 'queued-with-finding', 'applied', ?5, ?6)",
            params![
                "prp_queued_marker",
                exec_id,
                chore_id,
                payload_json,
                pending_ref,
                crate::now_string(),
            ],
        )
        .unwrap();
    }

    db.dismiss_operator_question_from(&chore_id, None, Some("close blocker"), "human", None)
        .unwrap();

    let raised: Vec<_> = db
        .list_operator_questions(&chore_id)
        .unwrap()
        .into_iter()
        .filter(|q| q.status == OperatorQuestionStatus::Open)
        .collect();
    assert_eq!(raised.len(), 1);
    let question_id = raised[0].question.id.clone();

    let stored_decision = {
        let conn = db.connect().unwrap();
        decision_for_question(&conn, &question_id)
            .unwrap()
            .expect("raised question must record a major deferral decision")
    };
    assert_eq!(stored_decision.marker_line, expected_marker);

    db.record_worker_pr_completion(
        &exec_id,
        "https://github.com/owner/repo/pull/703",
        None,
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .unwrap();
    db.answer_operator_question_with(
        &chore_id,
        OperatorAnswer::MultipleChoice {
            value: CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
        },
        &StubOpenPrChecker,
    )
    .unwrap();

    let followups = deferred_scope_followups(&db, &product_id);
    assert_eq!(followups.len(), 1);
    assert!(
        followups[0].description.contains(&expected_marker),
        "follow-up description must preserve the canonical marker line:\n{}",
        followups[0].description
    );
    let parsed = crate::deferred_scope::detect_deferred_scope_items(&followups[0].description);
    assert_eq!(parsed.len(), 1);
    assert!(parsed[0].is_well_formed(), "warning: {:?}", parsed[0].parse_warning);
    assert_eq!(parsed[0].marker_line, expected_marker);
    assert_eq!(
        crate::deferred_scope::marker_finding_id(&parsed[0].marker_line).as_deref(),
        Some("F-42 'scope' check")
    );
}

const MERGE_PR: &str = "https://github.com/owner/repo/pull/5758";

fn bind_pr_keep_blocked(db: &WorkDb, chore_id: &str, pr_url: &str) {
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![chore_id, pr_url])
        .unwrap();
}

#[test]
fn merging_a_card_blocked_on_an_open_major_deferred_scope_question_files_followups() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, exec_id) = setup_chore_with_execution(&db, "Publish 102 verified comparisons");
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "97 of 102 comparison slots remain unfilled",
        "batch size limit",
        "merge-open-major",
        ProposalApplyFlags::default(),
    );
    submit_deferral(
        &db,
        &exec_id,
        &chore_id,
        "80 of 90 docs remain unwritten",
        "docs were out of the first batch",
        "merge-open-major-second",
        ProposalApplyFlags::default(),
    );
    bind_pr_keep_blocked(&db, &chore_id, MERGE_PR);

    let origin = get_chore(&db, &chore_id);
    assert_eq!(origin.status, TaskStatus::Blocked);
    assert_eq!(origin.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let open_question_id = db
        .list_operator_questions(&chore_id)
        .unwrap()
        .into_iter()
        .find(|q| q.status == OperatorQuestionStatus::Open)
        .expect("major deferred-scope question should be open before merge")
        .question
        .id;
    assert!(deferred_scope_followups(&db, &product_id).is_empty());

    let obs = db.observe_chore_pr_merged(&chore_id, MERGE_PR).unwrap();
    assert!(obs.completed_task.is_some());
    let finished = get_chore(&db, &chore_id);
    assert_eq!(finished.status, TaskStatus::Done);
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    let candidates = db.list_candidates(&product_id).unwrap();
    assert_eq!(
        candidates.len(),
        2,
        "merging with an open major deferred-scope question must preserve a candidate for each recorded slice"
    );
    assert!(
        db.list_operator_questions(&chore_id)
            .unwrap()
            .iter()
            .all(|q| q.question.id != open_question_id || q.status != OperatorQuestionStatus::Open),
        "the unanswered major deferred-scope question must not stay open on a Done card"
    );
}

#[test]
fn merging_a_card_with_queued_pending_major_deferral_files_a_followup() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product_id, chore_id, _exec_id) = open_major_deferral_after_queued_other_question(&db);
    bind_pr_keep_blocked(&db, &chore_id, MERGE_PR);
    assert!(deferred_scope_followups(&db, &product_id).is_empty());

    let obs = db.observe_chore_pr_merged(&chore_id, MERGE_PR).unwrap();
    assert!(obs.completed_task.is_some());
    assert_eq!(get_chore(&db, &chore_id).status, TaskStatus::Done);
    assert!(deferred_scope_followups(&db, &product_id).is_empty());
    let candidates = db.list_candidates(&product_id).unwrap();
    assert_eq!(
        candidates.len(),
        1,
        "queued pending-major-deferral rows must be preserved as candidates on merge"
    );
    let pending_ref = crate::deferred_scope_owner_gate::pending_major_deferral_ref(&chore_id);
    let applied_ref: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT applied_ref FROM worker_proposals WHERE idempotency_key = 'blocked-by-other-question'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(
        applied_ref, pending_ref,
        "queued declaration must leave pending-major-deferral after the origin becomes terminal"
    );
}

#[test]
fn major_later_proposals_preserve_drop_and_split_and_release_after_merge() {
    use boss_protocol::{DeferredScopeCategory, DeferredScopeProposalPayload, FollowupPart, ProposedOutcome};
    for drop_work in [false, true] {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_product(&db);
        let project = db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product)
                    .name("Comparison coverage")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let origin = db
            .create_task(
                boss_protocol::CreateTaskInput::builder()
                    .product_id(&product)
                    .project_id(&project.id)
                    .name("Publish comparisons")
                    .description("Publish 102 verified comparison items.")
                    .build(),
            )
            .unwrap()
            .id;
        db.update_work_item(
            &origin,
            boss_protocol::WorkItemPatch::builder().status("active").build(),
        )
        .unwrap();
        let execution = crate::test_support::create_execution_started_now(&db, &origin);
        let part = |title: &str| FollowupPart {
            title: title.into(),
            brief: format!("Implement {title} with regression coverage."),
            fits_one_pr: true,
        };
        let outcome = if drop_work {
            ProposedOutcome::Drop {
                reason: "The remaining comparisons have no consumers".into(),
            }
        } else {
            ProposedOutcome::File {
                parts: vec![part("Report comparisons"), part("Export comparisons")],
            }
        };
        let payload = DeferredScopeProposalPayload::builder()
            .category(DeferredScopeCategory::Later)
            .summary("97 of 102 comparisons remain")
            .reason("Keep the first five changes independently reviewable")
            .proposed_outcome(outcome.clone())
            .build();
        let submitted = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution,
                    work_item_id: &origin,
                    kind: ProposalKind::DeferredScope,
                    payload_json: &serde_json::to_string(&payload).unwrap(),
                    idempotency_key: "major-proposed-outcome",
                },
                ProposalApplyFlags::default(),
            )
            .unwrap()
            .unwrap();
        let question = db.list_operator_questions(&origin).unwrap().remove(0).question;
        assert_eq!(submitted.proposal.applied_ref.as_deref(), Some(question.id.as_str()));
        let id = crate::left_out_proposals::candidate_for_proposal(&db.connect().unwrap(), &submitted.proposal.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            crate::left_out_work::stored_outcome(&db.connect().unwrap(), &id).unwrap(),
            Some(outcome)
        );
        if drop_work {
            assert!(
                question.explanation.contains("Proposed: drop it"),
                "{}",
                question.explanation
            );
        } else {
            assert!(
                question.explanation.contains("Report comparisons")
                    && question.explanation.contains("Export comparisons"),
                "{}",
                question.explanation
            );
        }
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
                params![origin, "https://github.com/org/repo/pull/42"],
            )
            .unwrap();
        let choice = if drop_work {
            CHOICE_ACCEPT_PERMANENTLY
        } else {
            CHOICE_SHIP_AND_FOLLOWUP
        };
        let answer = OperatorAnswer::MultipleChoice {
            value: choice.to_owned(),
        };
        db.answer_operator_question_with(&question.id, answer.clone(), &StubOpenPrChecker)
            .unwrap();
        let _ = db.answer_operator_question_with(&question.id, answer, &StubOpenPrChecker);
        let conn = db.connect().unwrap();
        let ids = conn
            .prepare("SELECT id FROM tasks WHERE created_via = ?1 ORDER BY rowid")
            .unwrap()
            .query_map([format!("candidate:{id}")], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        if drop_work {
            assert!(ids.is_empty());
            let candidate = crate::candidate_tasks::get_candidate_in_tx(&conn, &id)
                .unwrap()
                .unwrap();
            assert!(candidate.owner_final);
            assert_eq!(candidate.state, "rejected");
        } else {
            assert_eq!(ids.len(), 2);
            for task in &ids {
                let task = query_task(&conn, task).unwrap().unwrap();
                assert_eq!(task.project_id.as_deref(), Some(project.id.as_str()));
                assert!(task.autostart);
                assert_eq!(task.status, TaskStatus::Blocked);
            }
            let edge: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM work_item_dependencies WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = 'blocks')", params![ids[1], ids[0]], |row| row.get(0)).unwrap();
            assert!(edge);
            drop(conn);
            db.mark_chore_pr_merged(&origin, "https://github.com/org/repo/pull/42")
                .unwrap();
            let conn = db.connect().unwrap();
            assert_ne!(query_task(&conn, &ids[0]).unwrap().unwrap().status, TaskStatus::Blocked);
            assert_eq!(query_task(&conn, &ids[1]).unwrap().unwrap().status, TaskStatus::Blocked);
        }
    }
}

#[test]
fn major_later_matching_rejected_suggestion_reopens_and_files_with_project_and_split() {
    use boss_protocol::{DeferredScopeCategory, DeferredScopeProposalPayload, FollowupPart, ProposedOutcome};
    let (_dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_product(&db);
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&product)
                .name("Comparison coverage")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let origin = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(&product)
                .project_id(&project.id)
                .name("Publish comparisons")
                .description("Publish 102 verified comparison items.")
                .build(),
        )
        .unwrap()
        .id;
    db.update_work_item(
        &origin,
        boss_protocol::WorkItemPatch::builder().status("active").build(),
    )
    .unwrap();
    let execution = crate::test_support::create_execution_started_now(&db, &origin);
    let part = |title: &str| FollowupPart {
        title: title.into(),
        brief: format!("Implement {title} with regression coverage."),
        fits_one_pr: true,
    };
    let split = ProposedOutcome::File {
        parts: vec![part("Report comparisons"), part("Export comparisons")],
    };
    let prior_payload = DeferredScopeProposalPayload::builder()
        .category(DeferredScopeCategory::Later)
        .summary("97 of 102 comparisons remain")
        .reason("Keep the first five changes independently reviewable")
        .proposed_outcome(split.clone())
        .build();
    let prior_id = {
        let conn = db.connect().unwrap();
        let outcome = crate::left_out_proposals::intake(&conn, &execution, "prior-proposal", &prior_payload).unwrap();
        let crate::candidate_tasks::CandidateIntakeOutcome::Created(id) = outcome else {
            panic!("expected created candidate, got {outcome:?}");
        };
        crate::left_out_work::store_outcome(&conn, &id, &split).unwrap();
        let mut conn = conn;
        let tx = conn.transaction().unwrap();
        crate::left_out_work::drop_candidate_in_tx(&mut PendingEvents::new(), &tx, &id, "human").unwrap();
        tx.commit().unwrap();
        id
    };
    let payload = DeferredScopeProposalPayload::builder()
        .category(DeferredScopeCategory::Later)
        .summary("97 of 102 comparisons remain")
        .reason("Keep the first five changes independently reviewable")
        .build();
    let submitted = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "major-reopen-rejected",
            },
            ProposalApplyFlags::default(),
        )
        .unwrap()
        .unwrap();
    let question = db.list_operator_questions(&origin).unwrap().remove(0).question;
    assert_eq!(submitted.proposal.applied_ref.as_deref(), Some(question.id.as_str()));
    assert!(
        question.explanation.contains("it was declined earlier")
            && question.explanation.contains("Report comparisons")
            && question.explanation.contains("Export comparisons"),
        "{}",
        question.explanation
    );
    let mapped =
        crate::left_out_proposals::candidate_for_proposal(&db.connect().unwrap(), &submitted.proposal.id).unwrap();
    assert_eq!(mapped.as_deref(), Some(prior_id.as_str()));
    db.answer_operator_question_with(
        &question.id,
        OperatorAnswer::MultipleChoice {
            value: CHOICE_SHIP_AND_FOLLOWUP.to_owned(),
        },
        &StubOpenPrChecker,
    )
    .unwrap();
    let conn = db.connect().unwrap();
    let ids = conn
        .prepare("SELECT id FROM tasks WHERE created_via = ?1 ORDER BY rowid")
        .unwrap()
        .query_map([format!("candidate:{prior_id}")], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(ids.len(), 2, "must file the reviewed split instead of a held chore");
    for task_id in &ids {
        let task = query_task(&conn, task_id).unwrap().unwrap();
        assert_eq!(task.project_id.as_deref(), Some(project.id.as_str()));
        assert!(task.autostart);
    }
    let held_chores: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via LIKE 'deferred-scope:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(held_chores, 0);
}

#[test]
fn merging_unanswered_major_later_work_saves_it_without_reviving_a_drop() {
    for (previously_dropped, queued) in [(false, false), (true, false), (false, true), (true, true)] {
        let db = WorkDb::open_in_memory().unwrap();
        let (product, origin, execution) = setup_chore_with_execution(&db, "Publish comparisons");
        let payload = boss_protocol::DeferredScopeProposalPayload::builder()
            .category(boss_protocol::DeferredScopeCategory::Later)
            .summary("97 of 102 comparisons remain")
            .reason("Keep the first five changes independently reviewable")
            .build();
        let submitted = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution,
                    work_item_id: &origin,
                    kind: ProposalKind::DeferredScope,
                    payload_json: &serde_json::to_string(&payload).unwrap(),
                    idempotency_key: "unanswered-major",
                },
                ProposalApplyFlags::default(),
            )
            .unwrap()
            .unwrap();
        let conn = db.connect().unwrap();
        let id = crate::left_out_proposals::candidate_for_proposal(&conn, &submitted.proposal.id)
            .unwrap()
            .unwrap();
        if previously_dropped {
            crate::left_out_work::drop_candidate_in_tx(&mut PendingEvents::new(), &conn, &id, "human").unwrap();
        }
        if queued {
            conn.execute("UPDATE products SET status = 'paused' WHERE id = ?1", [&product])
                .unwrap();
            conn.execute(
                "UPDATE worker_proposals SET applied_ref = ?2 WHERE id = ?1",
                params![submitted.proposal.id, pending_major_deferral_ref(&origin)],
            )
            .unwrap();
        }
        drop(conn);
        bind_pr_keep_blocked(&db, &origin, MERGE_PR);
        assert!(
            db.observe_chore_pr_merged(&origin, MERGE_PR)
                .unwrap()
                .completed_task
                .is_some()
        );
        assert!(deferred_scope_followups(&db, &product).is_empty());
        let conn = db.connect().unwrap();
        let candidate = crate::candidate_tasks::get_candidate_in_tx(&conn, &id)
            .unwrap()
            .unwrap();
        assert!(candidate.accepted_task_id.is_none());
        let created: i64 = conn
            .query_row(
                "SELECT count(*) FROM tasks WHERE created_via = ?1",
                [format!("candidate:{id}")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(created, 0);
        drop(conn);
        let open = db
            .list_operator_questions(&origin)
            .unwrap()
            .into_iter()
            .filter(|q| q.status == OperatorQuestionStatus::Open)
            .collect::<Vec<_>>();
        if previously_dropped {
            assert_eq!(candidate.state, "rejected");
            assert!(open.is_empty());
        } else {
            assert_eq!(open.len(), 1);
            assert!(serde_json::to_string(&open[0].question).unwrap().contains(&id));
        }
    }
}

#[test]
fn unavailable_major_origin_keeps_work_held_and_respects_prior_drop() {
    for (deleted, dropped) in [(false, false), (true, false), (false, true), (true, true)] {
        let db = WorkDb::open_in_memory().unwrap();
        let (product, origin, execution) = setup_chore_with_execution(&db, "Publish comparisons");
        let payload = boss_protocol::DeferredScopeProposalPayload::builder()
            .category(boss_protocol::DeferredScopeCategory::Later)
            .summary("97 of 102 comparisons remain")
            .reason("Keep the first five changes independently reviewable")
            .build();
        let submitted = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution,
                    work_item_id: &origin,
                    kind: ProposalKind::DeferredScope,
                    payload_json: &serde_json::to_string(&payload).unwrap(),
                    idempotency_key: "unavailable-major",
                },
                ProposalApplyFlags::default(),
            )
            .unwrap()
            .unwrap();
        let conn = db.connect().unwrap();
        let id = crate::left_out_proposals::candidate_for_proposal(&conn, &submitted.proposal.id)
            .unwrap()
            .unwrap();
        if dropped {
            crate::left_out_work::drop_candidate_in_tx(&mut PendingEvents::new(), &conn, &id, "human").unwrap();
        }
        conn.execute(
            "UPDATE tasks SET status = 'archived', deleted_at = ?2 WHERE id = ?1",
            params![origin, deleted.then(now_string)],
        )
        .unwrap();
        let result = crate::left_out_proposals::preserve_major(
            &conn,
            &mut PendingEvents::new(),
            &execution,
            &submitted.proposal.id,
            &payload.marker_line(),
        )
        .unwrap();
        drop(conn);
        let followups = deferred_scope_followups(&db, &product);
        if dropped {
            assert!(result.is_none());
            assert!(followups.is_empty());
        } else {
            assert_eq!(followups.len(), 1);
            assert_eq!(result.as_deref(), Some(followups[0].id.as_str()));
            assert!(!followups[0].autostart);
        }
    }
}

#[test]
fn merging_major_deferral_reuses_existing_covering_work() {
    let db = WorkDb::open_in_memory().unwrap();
    let (product, origin, execution) = setup_chore_with_execution(&db, "Publish comparisons");
    let covering = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(&product)
                .name("Deferred: 97 of 102 comparisons remain")
                .description("Finish the remaining comparisons")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let payload = boss_protocol::DeferredScopeProposalPayload::builder()
        .category(boss_protocol::DeferredScopeCategory::Later)
        .summary("97 of 102 comparisons remain")
        .reason("Keep the first five changes independently reviewable")
        .build();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &execution,
            work_item_id: &origin,
            kind: ProposalKind::DeferredScope,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "covered-major",
        },
        ProposalApplyFlags::default(),
    )
    .unwrap()
    .unwrap();
    bind_pr_keep_blocked(&db, &origin, MERGE_PR);
    assert!(
        db.observe_chore_pr_merged(&origin, MERGE_PR)
            .unwrap()
            .completed_task
            .is_some()
    );
    assert!(deferred_scope_followups(&db, &product).is_empty());
    assert!(!get_chore(&db, &covering.id).autostart);
    let conn = db.connect().unwrap();
    let preserved: String = conn
        .query_row(
            "SELECT followup_task_id FROM deferred_scope_owner_decisions WHERE origin_task_id = ?1",
            [&origin],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(preserved, covering.id);
}
