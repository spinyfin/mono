use super::super::finding_dispositions::tests::{fixture_for_review, fixture_with_revision};
use super::regression_tests::{dispose_citing, file_scope_record, followups, resume_execution, scope_review_for_pr};
use super::*;
use boss_pr_review::{
    RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingResolution,
    ReviewResult,
};
use boss_protocol::{
    FindingDisposition, FindingDispositionProposalPayload, FollowupPart, LEFT_OUT_DROP, LEFT_OUT_FILE, OperatorAnswer,
    OperatorChoiceItem, OperatorChoiceOption, ProposalKind, ProposalState, ProposedOutcome, RunDoneOutcome,
    RunDoneProposalPayload,
};

pub(super) fn medium_findings(count: usize) -> ReviewResult {
    ReviewResult {
        pr_url: "https://github.com/org/repo/pull/42".into(),
        head_sha: "cafebabe".into(),
        summary: "Several issues.".into(),
        revision_warranted: true,
        findings: (1..=count)
            .map(|n| {
                ReviewFinding::builder()
                    .id(format!("f_{n}"))
                    .sources(vec!["claude_reviewer".into()])
                    .severity(ReviewFindingSeverity::Medium)
                    .category(ReviewFindingCategory::Tests)
                    .file("src/lib.rs")
                    .title(format!("Finding {n}"))
                    .detail("Detail.")
                    .confidence(ReviewFindingConfidence::Medium)
                    .build()
            })
            .collect(),
        regression_check: RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    }
}

pub(super) fn reject(db: &WorkDb, revision_id: &str, execution_id: &str, finding_id: &str) {
    let payload = serde_json::to_string(&FindingDispositionProposalPayload {
        finding_id: finding_id.into(),
        disposition: FindingDisposition::RejectedPremise,
        evidence: "src/lib.rs:42 already guards the empty case".into(),
    })
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id,
        work_item_id: revision_id,
        kind: ProposalKind::FindingDisposition,
        payload_json: &payload,
        idempotency_key: &format!("reject-{finding_id}"),
    })
    .unwrap()
    .unwrap_or_else(|err| panic!("rejecting {finding_id} was refused: {err:?}"));
}

/// One high `deferred_scope` finding, `C1`, optionally carrying the
/// structured request for a recorded scope disposition.
pub(super) fn high_deferred_scope(structured_resolution: bool) -> ReviewResult {
    let finding = ReviewFinding::builder()
        .id("C1")
        .sources(vec!["claude_reviewer".into()])
        .severity(ReviewFindingSeverity::High)
        .category(ReviewFindingCategory::DeferredScope)
        .file("src/lib.rs")
        .title("Case left without a hunk")
        .detail("Record that the work was handled by an earlier PR.")
        .confidence(ReviewFindingConfidence::High);
    let finding = if structured_resolution {
        finding
            .required_resolution(ReviewFindingResolution::ScopeDisposition)
            .resolution_rationale("The hunk already landed in mono#3780")
            .build()
    } else {
        finding.build()
    };
    ReviewResult {
        pr_url: "https://github.com/org/repo/pull/42".into(),
        head_sha: "cafebabe".into(),
        summary: "One deferral.".into(),
        revision_warranted: true,
        findings: vec![finding],
        regression_check: RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    }
}

pub(super) fn dispose(
    db: &WorkDb,
    revision_id: &str,
    execution_id: &str,
    finding_id: &str,
    disposition: FindingDisposition,
) -> std::result::Result<(), String> {
    let payload = serde_json::to_string(&FindingDispositionProposalPayload {
        finding_id: finding_id.into(),
        disposition,
        evidence: "`git log` shows mono#3780 landed the hunk at src/lib.rs:42".into(),
    })
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id,
        work_item_id: revision_id,
        kind: ProposalKind::FindingDisposition,
        payload_json: &payload,
        idempotency_key: &format!("dispose-{finding_id}-{}", disposition.as_str()),
    })
    .unwrap()
    .map(|_| ())
    .map_err(|err| err.message)
}

pub(super) fn run_done(
    db: &WorkDb,
    revision_id: &str,
    execution_id: &str,
    outcome: RunDoneOutcome,
    question: Option<OperatorQuestion>,
) -> std::result::Result<(), String> {
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome,
        summary: "Rejected the findings with evidence.".into(),
        question,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id,
        work_item_id: revision_id,
        kind: ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: &format!("done-{}", outcome.as_str()),
    })
    .unwrap()
    .map_err(|err| err.message)
    .and_then(|outcome| match outcome.proposal.state {
        ProposalState::Rejected => Err(outcome.proposal.decision_reason.unwrap_or_default()),
        _ => Ok(()),
    })
}

pub(super) fn decision() -> OperatorQuestion {
    OperatorQuestion {
        text: "Confirm that these review findings were wrongly raised?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(CONFIRM_REJECTIONS),
            OperatorChoiceOption::resume(OVERTURN_REJECTIONS),
        ]),
        explanation: "Context:\nThe revision rejected findings.\nRecommendation:\nI recommend Confirm.".into(),
    }
}

pub(super) fn triggered(db: &WorkDb, revision_id: &str) -> Vec<(String, bool)> {
    db.list_finding_dispositions_for_work_item(revision_id)
        .unwrap()
        .into_iter()
        .map(|row| (row.finding_id, row.triggered_confirmation))
        .collect()
}

#[test]
fn the_owners_answer_is_recorded_on_every_rejection_and_an_overturned_one_cannot_be_rejected_again() {
    let (db, revision_id, execution_id, _) = fixture_with_revision("overturn");
    reject(&db, &revision_id, &execution_id, "f_1");
    run_done(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(decision()),
    )
    .unwrap();
    db.record_worker_awaiting_operator_answer(&execution_id, "needs the owner", &decision())
        .unwrap();
    let question_id = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();

    db.answer_operator_question(
        &question_id,
        OperatorAnswer::MultipleChoice {
            value: OVERTURN_REJECTIONS.into(),
        },
    )
    .unwrap();

    let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].owner_answer.as_deref(), Some(ANSWER_OVERTURNED));
    assert!(
        rows[0].owner_answered_at.is_some(),
        "the answer is stored with its timestamp"
    );

    let payload = serde_json::to_string(&FindingDispositionProposalPayload {
        finding_id: "f_1".into(),
        disposition: FindingDisposition::RejectedPremise,
        evidence: "src/lib.rs:42 guards it".into(),
    })
    .unwrap();
    let err = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: "again",
        })
        .unwrap()
        .expect_err("an overturned rejection cannot be repeated");
    assert!(err.message.contains("overturned"), "{}", err.message);
}

pub(super) fn run_done_with_key(
    db: &WorkDb,
    revision_id: &str,
    execution_id: &str,
    outcome: RunDoneOutcome,
    question: Option<OperatorQuestion>,
    key: &str,
) -> std::result::Result<(), String> {
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome,
        summary: "Rejected the findings with evidence.".into(),
        question,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id,
        work_item_id: revision_id,
        kind: ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: key,
    })
    .unwrap()
    .map_err(|err| err.message)
    .and_then(|outcome| match outcome.proposal.state {
        ProposalState::Rejected => Err(outcome.proposal.decision_reason.unwrap_or_default()),
        _ => Ok(()),
    })
}

#[test]
fn threshold_crossed_then_worker_ends_without_done_raises_engine_decision_and_records_answer() {
    let (db, revision_id, execution_id, _) = fixture_with_revision("crash-raises");
    reject(&db, &revision_id, &execution_id, "f_1");

    // The nudge breaker ends the worker without a done declaration.
    db.record_worker_failure_with_basis(
        &execution_id,
        "worker exited unexpectedly",
        boss_protocol::WorkerFailureBasis::NudgeBreaker,
    )
    .unwrap();

    let WorkItem::Task(task) = db.get_work_item(&revision_id).unwrap() else {
        panic!("expected revision task");
    };
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(
        task.blocked_detail.as_deref(),
        Some("Leave #42 as it is instead of making these changes: Missing null guard?"),
        "raising the decision already parks; the worker-failure path must not fold the explanation into blocked_detail"
    );

    let questions = db.list_operator_questions(&revision_id).unwrap();
    assert_eq!(questions.len(), 1, "engine must raise one open decision: {questions:?}");
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    for pending in db.prepare_finding_decisions().unwrap() {
        assert!(db.finish_finding_decision(&pending, &pending.original).unwrap());
    }
    let stored_q = db
        .execution_operator_question(&execution_id)
        .unwrap()
        .expect("execution_operator_question must surface the engine-raised decision");
    assert!(is_confirmation_decision(&stored_q));
    assert!(
        stored_q.explanation.contains("Missing null guard"),
        "decision must name the finding title: {}",
        stored_q.explanation
    );
    assert!(
        stored_q
            .explanation
            .contains("src/lib.rs:42 already guards the empty case"),
        "decision must include the worker's evidence: {}",
        stored_q.explanation
    );
    assert!(
        stored_q.explanation.contains(DECISION_RECOMMENDATION),
        "decision must not presume Confirm: {}",
        stored_q.explanation
    );
    assert!(
        !stored_q
            .explanation
            .contains("I recommend Confirm because the evidence recorded with each rejection"),
        "canned Confirm recommendation must be gone: {}",
        stored_q.explanation
    );

    let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
    assert_eq!(
        rows[0].confirmation_question_id.as_deref(),
        Some(questions[0].question.id.as_str())
    );

    db.answer_operator_question(
        &questions[0].question.id,
        OperatorAnswer::MultipleChoice {
            value: CONFIRM_REJECTIONS.into(),
        },
    )
    .unwrap();
    let answered = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
    assert_eq!(answered[0].owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
    assert!(answered[0].owner_answered_at.is_some());
}

#[test]
fn a_bare_blocked_declaration_is_accepted_while_rejections_are_owed() {
    let (db, revision_id, execution_id, _) = fixture_with_revision("accept-bare-blocked");
    reject(&db, &revision_id, &execution_id, "f_1");

    run_done_with_key(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        None,
        "blocked-bare",
    )
    .expect("saying the run cannot finish claims nothing about the rejections");
}

#[test]
fn unrelated_blocked_declaration_and_mismatched_choice_labels_are_refused() {
    let (db, revision_id, execution_id, _) = fixture_with_revision("refuse-bad-blocked");
    reject(&db, &revision_id, &execution_id, "f_1");
    // With the flag off, an unfinished report is held to the same rule as success.
    db.set_metadata(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG, "false")
        .unwrap();

    // Bare `blocked` with no question is refused.
    let bare = run_done_with_key(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        None,
        "blocked-bare",
    )
    .expect_err("unrelated blocked without question must be refused while rejections are owed");
    assert!(bare.contains(CONFIRM_REJECTIONS), "{bare}");

    // `blocked` with an unrelated Yes/No question is refused.
    let unrelated_q = OperatorQuestion {
        text: "Should I bump the timeout?".into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nTimeout hit.\nYes:\nBump it.\nNo:\nLeave it.\nRecommendation:\nYes.".into(),
    };
    let unrelated = run_done_with_key(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(unrelated_q),
        "blocked-unrelated",
    )
    .expect_err("unrelated question must be refused while rejections are owed");
    assert!(unrelated.contains(CONFIRM_REJECTIONS), "{unrelated}");

    // `blocked` with paraphrased / mismatched choice labels is refused so the answer cannot be lost.
    let paraphrased_q = OperatorQuestion {
        text: "Confirm rejections?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Accept rejections"),
            OperatorChoiceOption::resume("Fix them instead"),
        ]),
        explanation: "Context:\nParaphrased.\nRecommendation:\nAccept.".into(),
    };
    let mismatched = run_done_with_key(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(paraphrased_q),
        "blocked-paraphrased",
    )
    .expect_err("mismatched choice labels must be refused");
    assert!(mismatched.contains(CONFIRM_REJECTIONS), "{mismatched}");
    assert!(db.list_operator_questions(&revision_id).unwrap().is_empty());

    // Exact decision is accepted and linked.
    run_done_with_key(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(decision()),
        "blocked-exact",
    )
    .expect("exact decision must be accepted");
    assert_eq!(db.list_operator_questions(&revision_id).unwrap().len(), 1);
}

#[test]
fn pending_decision_cannot_be_superseded_by_other_declarations() {
    let (db, task, execution, _) = fixture_with_revision("pending-guard");
    reject(&db, &task, &execution, "f_1");
    run_done_with_key(
        &db,
        &task,
        &execution,
        RunDoneOutcome::Blocked,
        Some(decision()),
        "confirm",
    )
    .unwrap();
    for (key, outcome, question) in [
        ("delivered", RunDoneOutcome::Delivered, None),
        ("no-change", RunDoneOutcome::NoChangesNeeded, None),
        (
            "unrelated",
            RunDoneOutcome::Blocked,
            Some(OperatorQuestion {
                text: "Change timeout?".into(),
                answer_type: OperatorAnswerType::YesNo,
                explanation: "Context: timeout".into(),
            }),
        ),
    ] {
        assert!(run_done_with_key(&db, &task, &execution, outcome, question, key).is_err());
        assert_eq!(
            db.list_operator_questions(&task).unwrap()[0].status,
            boss_protocol::OperatorQuestionStatus::Open
        );
    }
}

#[test]
fn crash_and_driver_fatal_raise_confirmation() {
    for fatal in [false, true] {
        let (db, task, execution, _) = fixture_with_revision(if fatal { "driver-fatal" } else { "orphan" });
        reject(&db, &task, &execution, "f_1");
        if fatal {
            db.fail_pane_parked_execution(&execution, "fatal").unwrap();
        } else {
            db.mark_execution_orphaned(&execution, "dead").unwrap();
        }
        let WorkItem::Task(task_row) = db.get_work_item(&task).unwrap() else {
            panic!("task");
        };
        assert_eq!(task_row.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert_eq!(
            db.list_operator_questions(&task).unwrap()[0].status,
            boss_protocol::OperatorQuestionStatus::Open
        );
    }
}

fn two_high_findings() -> ReviewResult {
    ReviewResult {
        pr_url: "https://github.com/org/repo/pull/42".into(),
        head_sha: "cafebabe".into(),
        summary: "Two high issues.".into(),
        revision_warranted: true,
        findings: ["f_1", "f_2"]
            .into_iter()
            .map(|id| {
                ReviewFinding::builder()
                    .id(id)
                    .sources(vec!["claude_reviewer".into()])
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::Correctness)
                    .file("src/lib.rs")
                    .title(format!("High {id}"))
                    .detail("Detail.")
                    .confidence(ReviewFindingConfidence::High)
                    .build()
            })
            .collect(),
        regression_check: RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    }
}

#[test]
fn new_high_rejection_after_confirm_or_overturn_triggers_a_fresh_decision() {
    for (tag, first_choice, expected_first_answer) in [
        ("after-confirm", CONFIRM_REJECTIONS, ANSWER_CONFIRMED),
        ("after-overturn", OVERTURN_REJECTIONS, ANSWER_OVERTURNED),
    ] {
        let (db, revision_id, exec1, _) = fixture_for_review(tag, &two_high_findings());
        reject(&db, &revision_id, &exec1, "f_1");
        run_done_with_key(
            &db,
            &revision_id,
            &exec1,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "done-1",
        )
        .unwrap();
        db.record_worker_awaiting_operator_answer(&exec1, "needs owner", &decision())
            .unwrap();
        let q1 = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();
        db.answer_operator_question(
            &q1,
            OperatorAnswer::MultipleChoice {
                value: first_choice.into(),
            },
        )
        .unwrap();

        // Simulate the resumed revision execution running and rejecting a second high finding.
        let exec2 = next_id("exec");
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision_id])
                .unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                 VALUES (?1, ?2, 'revision_implementation', 'running', 'https://github.com/org/repo', ?3)",
                params![&exec2, &revision_id, now_string()],
            )
            .unwrap();
        }

        reject(&db, &revision_id, &exec2, "f_2");
        let refusal = run_done_with_key(
            &db,
            &revision_id,
            &exec2,
            RunDoneOutcome::Delivered,
            None,
            "done-2-delivered",
        )
        .expect_err("a new high rejection after prior decision must still require owner confirmation");
        assert!(refusal.contains("f_2"), "{refusal}");
        assert!(
            !refusal.contains("f_1"),
            "already-answered f_1 must not be re-asked: {refusal}"
        );

        run_done_with_key(
            &db,
            &revision_id,
            &exec2,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "done-2-blocked",
        )
        .unwrap();
        let questions = db.list_operator_questions(&revision_id).unwrap();
        assert_eq!(questions.len(), 2, "must have two distinct decisions");
        let q2 = &questions[1].question.id;
        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].finding_id, "f_1");
        assert_eq!(rows[0].confirmation_question_id.as_deref(), Some(q1.as_str()));
        assert_eq!(rows[0].owner_answer.as_deref(), Some(expected_first_answer));
        assert_eq!(rows[1].finding_id, "f_2");
        assert_eq!(rows[1].confirmation_question_id.as_deref(), Some(q2.as_str()));
        assert_eq!(rows[1].owner_answer, None);
    }
}

#[test]
fn one_line_summary_skips_abbreviations_and_lowercase_continuations() {
    assert_eq!(
        one_line_finding_summary("Handle the empty case, e.g. when the list is empty.").as_deref(),
        Some("Handle the empty case, e.g. when the list is empty.")
    );
    assert_eq!(
        one_line_finding_summary("Do the first thing. Then do the second.").as_deref(),
        Some("Do the first thing.")
    );
    assert_eq!(
        one_line_finding_summary("Retry failed items. Then log.").as_deref(),
        Some("Retry failed items.")
    );
    assert_eq!(
        one_line_finding_summary("Covers two systems. Also X.").as_deref(),
        Some("Covers two systems.")
    );
    assert_eq!(
        one_line_finding_summary("See Dr. Smith for details. Next sentence.").as_deref(),
        Some("See Dr. Smith for details.")
    );
}

#[test]
fn source_link_ignores_worker_evidence_and_foreign_prs() {
    let (url, label) = source_link_for_finding(
        &["No comment URL in the finding body."],
        Some("https://github.com/spinyfin/mono/pull/4315"),
        Some(4315),
    );
    assert_eq!(url.as_deref(), Some("https://github.com/spinyfin/mono/pull/4315"));
    assert_eq!(label.as_deref(), Some("PR #4315"));

    let (url, label) = source_link_for_finding(
        &["See https://github.com/other/repo/pull/9#discussion_r1."],
        Some("https://github.com/spinyfin/mono/pull/4315"),
        Some(4315),
    );
    assert_eq!(url.as_deref(), Some("https://github.com/spinyfin/mono/pull/4315"));
    assert_eq!(label.as_deref(), Some("PR #4315"));
}

#[test]
fn high_deferred_scope_finding_without_the_structured_field_still_gates_an_already_handled_rejection() {
    let (db, revision_id, execution_id, _) = fixture_for_review("unstructured", &high_deferred_scope(false));

    let refused = dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::ScopeDisposition,
    )
    .expect_err("a finding that does not ask for a resolution cannot be dismissed as one");
    assert!(refused.contains("does not ask for a scope disposition"), "{refused}");
    assert!(
        db.list_finding_dispositions_for_work_item(&revision_id)
            .unwrap()
            .is_empty()
    );

    dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::AlreadyHandled,
    )
    .unwrap();
    assert_eq!(triggered(&db, &revision_id), vec![("C1".into(), true)]);
    let refusal = run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
        .expect_err("a rejected high finding still needs the owner");
    assert!(
        refusal.contains(CONFIRM_REJECTIONS) && refusal.contains(OVERTURN_REJECTIONS),
        "{refusal}"
    );
}

#[test]
fn rejected_premise_on_a_high_finding_still_gates_even_when_it_asked_for_a_disposition() {
    let (db, revision_id, execution_id, _) = fixture_for_review("premise", &high_deferred_scope(true));
    dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::RejectedPremise,
    )
    .unwrap();

    assert_eq!(triggered(&db, &revision_id), vec![("C1".into(), true)]);
    run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
        .expect_err("disputing a high finding is a rejection and needs the owner");
    run_done(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(decision()),
    )
    .expect("the confirm/overturn decision is still accepted");
}

#[test]
fn resolutions_do_not_count_toward_the_majority_threshold() {
    let (db, revision_id, execution_id, _) = fixture_for_review("majority-resolved", &medium_findings(3));
    // `medium_findings` carries no structured request, so reject the one
    // finding and show a recorded resolution row cannot add to the count.
    reject(&db, &revision_id, &execution_id, "f_1");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_finding_dispositions
                 (id, proposal_id, work_item_id, review_round, finding_id, severity,
                  disposition, evidence, triggered_confirmation, created_at, updated_at)
             VALUES ('fdp_r', 'prop_r', ?1, 0, 'f_2', 'medium', 'scope_disposition',
                     'src/lib.rs:1', 0, '1', '1')",
            [&revision_id],
        )
        .unwrap();
        evaluate_trigger(&conn, &revision_id, 3, &ReviewFindingSeverity::Medium).unwrap();
    }
    let mut rows = triggered(&db, &revision_id);
    rows.sort();
    assert_eq!(
        rows,
        vec![("f_1".into(), false), ("f_2".into(), false)],
        "one rejection of three is not a majority, and the resolution is not a rejection"
    );
}

#[test]
fn rejecting_half_or_fewer_of_the_findings_is_recorded_without_asking() {
    let (db, revision_id, execution_id, _) = fixture_for_review("half", &medium_findings(4));
    reject(&db, &revision_id, &execution_id, "f_1");
    reject(&db, &revision_id, &execution_id, "f_2");

    assert_eq!(
        triggered(&db, &revision_id),
        vec![("f_1".into(), false), ("f_2".into(), false)],
        "two of four is exactly half, not more than half"
    );
    run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
        .expect("a revision that owes no decision can finish");
}

#[test]
fn rejecting_more_than_half_marks_every_rejection_and_blocks_finishing_until_asked() {
    let (db, revision_id, execution_id, _) = fixture_for_review("majority", &medium_findings(3));
    reject(&db, &revision_id, &execution_id, "f_1");
    assert_eq!(triggered(&db, &revision_id), vec![("f_1".into(), false)]);
    reject(&db, &revision_id, &execution_id, "f_2");
    assert_eq!(
        triggered(&db, &revision_id),
        vec![("f_1".into(), true), ("f_2".into(), true)],
        "crossing the threshold marks the earlier rejection too: one decision covers them all"
    );

    for outcome in [RunDoneOutcome::Delivered, RunDoneOutcome::NoChangesNeeded] {
        let refusal = run_done(&db, &revision_id, &execution_id, outcome, None)
            .expect_err("a revision owing a decision cannot finish");
        assert!(
            refusal.contains(CONFIRM_REJECTIONS) && refusal.contains(OVERTURN_REJECTIONS),
            "{refusal}"
        );
        assert!(refusal.contains("--outcome blocked"), "{refusal}");
    }
    run_done(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(decision()),
    )
    .expect("declaring blocked with the decision is the way out");

    let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
    let question_id = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();
    assert!(
        rows.iter()
            .all(|row| row.confirmation_question_id.as_deref() == Some(question_id.as_str())),
        "the question must be linked to every rejection it covers: {rows:?}"
    );
}

#[test]
fn rejecting_a_high_severity_finding_needs_the_owner_even_when_it_is_the_only_one() {
    let (db, revision_id, execution_id, _) = fixture_with_revision("high");
    reject(&db, &revision_id, &execution_id, "f_2");
    assert_eq!(
        triggered(&db, &revision_id),
        vec![("f_2".into(), false)],
        "a medium finding is one of two: half, not more"
    );
    reject(&db, &revision_id, &execution_id, "f_1");
    assert_eq!(
        triggered(&db, &revision_id),
        vec![("f_2".into(), true), ("f_1".into(), true)]
    );
}

fn stall_timeout_review() -> ReviewResult {
    let mut review = scope_review_for_pr("https://github.com/org/repo/pull/90");
    review.findings[0].title = "Missing stall timeout".into();
    review
}

#[test]
fn scope_disposition_does_not_auto_create_an_unclassified_task() {
    let (db, revision, execution, _) = fixture_for_review("no-eager-followup", &stall_timeout_review());
    dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();

    assert!(
        followups(&db, &revision).is_empty(),
        "scope_disposition without an explicit classified deferral must never auto-create a task"
    );
    let product_id = query_task(&db.connect().unwrap(), &revision)
        .unwrap()
        .unwrap()
        .product_id;
    assert!(db.list_candidates(&product_id).unwrap().is_empty());
    assert!(
        db.list_open_deferred_scope_attentions_for_product(&product_id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn deferral_naming_its_finding_is_linked_as_a_candidate_without_creating_a_task() {
    let (db, revision, execution, _) = fixture_for_review("marker-link", &stall_timeout_review());
    let declared = declare_scope(&db, &revision, &execution, Some("C1"), "remaining groups");
    dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();

    assert!(followups(&db, &revision).is_empty());
    assert!(declared.starts_with("cand_"), "{declared}");
    let (records, _, untracked) =
        resolve_scope_deferral_records(&db.connect().unwrap(), &revision, Some("C1")).unwrap();
    assert!(untracked.is_empty());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, declared);
}

#[test]
fn declaring_a_finding_after_its_disposition_links_the_classified_record() {
    let (db, revision, execution, _) = fixture_for_review("declare-after", &stall_timeout_review());
    dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();
    assert!(followups(&db, &revision).is_empty());

    let declared = declare_scope(&db, &revision, &execution, Some("C1"), "remaining groups");

    assert!(declared.starts_with("cand_"), "{declared}");
    assert!(followups(&db, &revision).is_empty());
    let (records, _, untracked) =
        resolve_scope_deferral_records(&db.connect().unwrap(), &revision, Some("C1")).unwrap();
    assert!(untracked.is_empty());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, declared);
}

/// `boss propose deferred-scope --category later`, returning the candidate id it applied to.
fn declare_scope(db: &WorkDb, task: &str, execution: &str, finding: Option<&str>, summary: &str) -> String {
    let payload = serde_json::to_string(
        &boss_protocol::DeferredScopeProposalPayload::builder()
            .category(boss_protocol::DeferredScopeCategory::Later)
            .maybe_finding(finding)
            .summary(summary)
            .reason("Split review")
            .build(),
    )
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: execution,
        work_item_id: task,
        kind: boss_protocol::ProposalKind::DeferredScope,
        payload_json: &payload,
        idempotency_key: summary,
    })
    .unwrap()
    .expect("deferred_scope proposal must apply")
    .proposal
    .applied_ref
    .expect("deferred_scope proposal produces a candidate id")
}

#[test]
fn followup_cited_from_an_earlier_run_is_reused() {
    let (db, revision, execution, _) = fixture_for_review("cited-earlier-run", &stall_timeout_review());
    let earlier = file_scope_record(&db, &execution, "earlier");
    let current = resume_execution(&db, &revision);
    dispose_citing(&db, &revision, &current, "C1", &earlier.id);

    let filed = followups(&db, &revision);
    assert_eq!(filed.len(), 1, "{filed:?}");
    assert_eq!(filed[0].id, earlier.id);
}

#[test]
fn per_finding_scope_card_goes_to_the_coordinator_through_propose_done() {
    for tracked in [true, false] {
        let (db, revision, execution, _) = fixture_for_review("per-item-routing", &stall_timeout_review());
        db.set_bg_coordinator_available(true).unwrap();
        if tracked {
            declare_scope(&db, &revision, &execution, Some("C1"), "remaining groups");
        }
        dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();
        let question = OperatorQuestion {
            text: "Leave finding C1 (high) out of this PR?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume(SCOPE_ACCEPT),
                OperatorChoiceOption::resume(SCOPE_FIX),
            ]),
            explanation: "Context:\nScope disposition owed.".into(),
        };
        let payload = serde_json::to_string(&RunDoneProposalPayload {
            outcome: RunDoneOutcome::Blocked,
            summary: "A scope decision is owed.".into(),
            question: Some(question.clone()),
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &revision,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "done-blocked",
            },
            crate::ProposalApplyFlags::default().with_background_coordinator(true),
        )
        .unwrap()
        .unwrap();
        db.record_worker_awaiting_operator_answer(&execution, "needs a decision", &question)
            .unwrap();
        let card = db.list_operator_questions(&revision).unwrap().remove(0);
        assert_eq!(card.status, boss_protocol::OperatorQuestionStatus::PendingGatekeeper);
        assert!(matches!(
            card.question.answer_type,
            OperatorAnswerType::PerItemChoice { .. }
        ));

        let event = db.get_active_gatekeeper_event_for_item(&revision).unwrap().unwrap();
        db.mark_gatekeeper_event_evaluating(&event.id, Some("spawn-tok"))
            .unwrap();
        let binding = crate::gatekeeper_guard::GatekeeperBinding {
            event_id: event.id,
            spawn_token: "spawn-tok".into(),
        };
        let accepted = db.resolve_gatekeeper_event(
            &binding,
            "The follow-up covers it.",
            boss_protocol::GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::MultipleChoice {
                    value: format!("C1={}", if tracked { LEFT_OUT_FILE } else { LEFT_OUT_DROP }),
                }),
            },
        );
        if tracked {
            accepted.unwrap();
            let row = &db.list_finding_dispositions_for_work_item(&revision).unwrap()[0];
            assert_eq!(row.owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
        } else {
            let refused = accepted.expect_err("untracked work cannot be dropped without the owner");
            let refusal = refused
                .downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
                .expect("must be GatekeeperError");
            assert_eq!(refusal.reason, boss_protocol::GatekeeperRefusal::HumanOnly);
        }
    }
}

#[test]
fn legacy_labelled_card_from_a_non_revision_run_links_that_runs_followup() {
    let (_dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    let chore = crate::test_support::create_test_chore(&db, product.id, "Split parser work");
    let execution = crate::test_support::create_ready_chore_execution(&db, &chore.id).id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    let filed = declare_scope(&db, &chore.id, &execution, None, "Remaining parser groups");
    let question = OperatorQuestion {
        text: "Leave the remaining parser groups for later?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(LEGACY_CONFIRM_SCOPE),
            OperatorChoiceOption::resume(LEGACY_REJECT_SCOPE),
        ]),
        explanation: "Context:\nThe parser work is split in two.".into(),
    };
    run_done(
        &db,
        &chore.id,
        &execution,
        RunDoneOutcome::Blocked,
        Some(question.clone()),
    )
    .unwrap();

    let card = db.list_operator_questions(&chore.id).unwrap().remove(0);
    assert_eq!(card.question.explanation, question.explanation);
    let deferral = card.question.answer_type.scope_deferral().unwrap();
    assert_eq!(deferral.records.len(), 1, "{deferral:?}");
    assert_eq!(deferral.records[0].id, filed);
}

#[test]
fn nonparkable_task_keeps_existing_question() {
    let (db, task, execution, _) = fixture_with_revision("nonparkable");
    reject(&db, &task, &execution, "f_1");
    run_done_with_key(
        &db,
        &task,
        &execution,
        RunDoneOutcome::Blocked,
        Some(decision()),
        "confirm",
    )
    .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE pr_review_finding_dispositions SET confirmation_question_id = NULL WHERE work_item_id = ?1",
        [&task],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&task])
        .unwrap();
    // Model an existing open decision on a non-parkable task.
    conn.execute(
        "UPDATE operator_questions SET status = 'open', withdrawn_reason = NULL WHERE work_item_id = ?1",
        [&task],
    )
    .unwrap();

    assert!(
        raise_engine_decision_in_tx(&conn, &execution, "engine:test", None)
            .unwrap()
            .is_none()
    );
    drop(conn);
    assert_eq!(
        db.list_operator_questions(&task).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Open
    );
}

#[test]
fn mark_execution_redundant_beside_live_worker_does_not_raise_decision() {
    let (db, revision_id, live_id, _) = fixture_with_revision("redundant-sibling");
    reject(&db, &revision_id, &live_id, "f_1");

    let sibling = next_id("exec");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
             VALUES (?1, ?2, 'revision_implementation', 'ready', 'https://github.com/org/repo', ?3)",
            params![&sibling, &revision_id, now_string()],
        )
        .unwrap();
    }
    db.mark_execution_redundant(&sibling).unwrap();

    let WorkItem::Task(task) = db.get_work_item(&revision_id).unwrap() else {
        panic!("expected revision task");
    };
    assert_eq!(task.status, TaskStatus::Active);
    assert!(
        task.blocked_reason.is_none(),
        "redundant duplicate must not park the live revision: {:?}",
        task.blocked_reason
    );
    assert!(
        db.list_operator_questions(&revision_id).unwrap().is_empty(),
        "redundant duplicate must not open a decision under the live worker"
    );

    run_done(&db, &revision_id, &live_id, RunDoneOutcome::Blocked, Some(decision()))
        .expect("the live worker's blocked-with-decision declaration must succeed");
    assert_eq!(db.list_operator_questions(&revision_id).unwrap().len(), 1);
}

#[test]
fn a_duplicate_open_task_covers_the_finding_without_a_candidate_origin() {
    let (db, revision, execution, _) = fixture_for_review("duplicate-cover", &stall_timeout_review());
    let product = query_task(&db.connect().unwrap(), &revision)
        .unwrap()
        .unwrap()
        .product_id;
    let task = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product)
                .name("Deferred: remaining groups")
                .description("Owns the remaining parser groups")
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET created_via = ?2 WHERE id = ?1",
            params![
                task.id,
                format!("{CREATED_VIA_DEFERRED_SCOPE_PREFIX}other-chain:proposal")
            ],
        )
        .unwrap();
    let applied = declare_scope(&db, &revision, &execution, Some("C1"), "remaining groups");
    assert_eq!(applied, task.id);
    dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();
    let (records, _, untracked) =
        resolve_scope_deferral_records(&db.connect().unwrap(), &revision, Some("C1")).unwrap();
    assert!(untracked.is_empty());
    assert_eq!(records[0].id, task.id);
    assert!(records[0].status.as_deref().unwrap().starts_with("existing task,"));
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    retire_rejected_deferral_record_in_tx(
        &db,
        &mut PendingEvents::new(),
        &tx,
        &revision,
        &task.id,
        "Fix here",
        crate::task_status_audit::WriteAttribution {
            actor: "human",
            provenance: None,
        },
    )
    .unwrap();
    assert_eq!(query_task(&tx, &task.id).unwrap().unwrap().status, task.status);
}

#[test]
fn evidence_display_preserves_citations_and_replaces_only_complete_record_ids() {
    let citations = "src/task_status_audit.rs:40 candidate_tasks.rs:150 run_done; the guard is kept at foo.rs:12; unreviewed code, task_, run_, rev_, proj_";
    assert_eq!(display_worker_evidence(citations).as_deref(), Some(citations));
    let rows = vec![OwedRejection {
        finding_id: "C1".into(),
        severity: "critical".into(),
        disposition: "rejected_premise".into(),
        evidence: citations.into(),
        review_round: 1,
    }];
    assert!(decision_explanation(&rows, &HashMap::new()).contains(citations));
    for id in ["cand_ab12_cd34", "gap_ab12_cd34", "task_ab12_cd34", "exec_ab12_cd34"] {
        let text = format!("See {id}, candidate_tasks.rs:150; the guard is kept at foo.rs:12.");
        let shown = display_worker_evidence(&text).unwrap();
        assert!(!shown.contains(id));
        assert!(shown.contains("[internal record reference omitted]"));
        assert!(shown.contains("candidate_tasks.rs:150; the guard is kept at foo.rs:12."));
    }
}

#[test]
fn mixed_scope_records_describe_owned_archival_candidate_removal_and_existing_tasks() {
    let record = |id: &str, summary: &str, status: Option<&str>| ScopeDeferralRecord {
        id: id.into(),
        work_item_id: "task_origin".into(),
        summary: summary.into(),
        display_id: None,
        status: status.map(str::to_owned),
        pr_url: None,
        reason: None,
    };
    let existing = record("task_existing", "Existing owner task", Some("existing task, todo"));
    let followup = record("task_followup", "Chain follow-up", Some("todo"));
    let candidate = record("cand_saved", "Saved remainder", Some("candidate, unreviewed"));

    let (confirm, reject) =
        build_confirm_and_reject_effects(&[existing.clone(), followup.clone()], SCOPE_ACCEPT, SCOPE_FIX);
    let reject = reject.unwrap();
    assert!(confirm.contains("Tracked in \"Chain follow-up\""));
    assert!(confirm.contains("Covered by existing task \"Existing owner task\""));
    assert!(reject.contains("archives \"Chain follow-up\" with the reason recorded"));
    assert!(reject.contains("Independently owned task \"Existing owner task\" remains open."));

    let (confirm, reject) =
        build_confirm_and_reject_effects(&[candidate.clone(), followup.clone()], SCOPE_ACCEPT, SCOPE_FIX);
    let reject = reject.unwrap();
    assert!(confirm.contains("Tracked in \"Chain follow-up\""));
    assert!(confirm.contains("this saved work is not a scheduled task"));
    assert!(reject.contains("archives \"Chain follow-up\" with the reason recorded"));
    assert!(reject.contains("removes this PR's deferral for \"Saved remainder\""));
    assert!(reject.contains("Saved work shared with another PR stays available to that PR."));

    let (confirm, reject) = build_confirm_and_reject_effects(&[existing, followup, candidate], SCOPE_ACCEPT, SCOPE_FIX);
    let reject = reject.unwrap();
    assert!(confirm.contains("Tracked in \"Chain follow-up\""));
    assert!(confirm.contains("Saved for consideration in \"Saved remainder\""));
    assert!(confirm.contains("Covered by existing task \"Existing owner task\""));
    assert!(reject.contains("archives \"Chain follow-up\" with the reason recorded"));
    assert!(reject.contains("removes this PR's deferral for \"Saved remainder\""));
    assert!(reject.contains("Independently owned task \"Existing owner task\" remains open."));
}

const LEFT_OUT_PR: &str = "https://github.com/org/repo/pull/42";

/// An item whose worker saved three pieces of `later` work that no review
/// finding covers: one too big for a single PR, one proposed as a drop, and one
/// with no proposed outcome.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Leftovers {
    dir: tempfile::TempDir,
    db: WorkDb,
    origin: String,
    execution: String,
    split: String,
    dropped: String,
    plain: String,
}

fn leftovers() -> Leftovers {
    let (dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_product(&db);
    let origin = crate::test_support::create_active_chore(&db, &product, "Move the readers");
    let execution = crate::test_support::create_execution_started_now(&db, &origin);
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status = 'running'", [])
        .unwrap();
    let defer = |summary: &str, outcome: Option<ProposedOutcome>| {
        let payload = boss_protocol::DeferredScopeProposalPayload::builder()
            .category(boss_protocol::DeferredScopeCategory::Later)
            .summary(summary)
            .reason("Kept this PR focused")
            .maybe_proposed_outcome(outcome)
            .build();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution,
            work_item_id: &origin,
            kind: ProposalKind::DeferredScope,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: summary,
        })
        .unwrap()
        .unwrap()
        .proposal
        .applied_ref
        .unwrap()
    };
    let part = |title: &str| FollowupPart {
        title: title.into(),
        brief: format!("{title} as described."),
        fits_one_pr: true,
    };
    let split = defer(
        "Move the remaining readers",
        Some(ProposedOutcome::File {
            parts: vec![part("Move the report readers"), part("Move the export readers")],
        }),
    );
    let dropped = defer(
        "Keep the old alias",
        Some(ProposedOutcome::Drop {
            reason: "Nothing calls it".into(),
        }),
    );
    let plain = defer("Cover the empty case", None);
    Leftovers::builder()
        .dir(dir)
        .db(db)
        .origin(origin)
        .execution(execution)
        .split(split)
        .dropped(dropped)
        .plain(plain)
        .build()
}

/// Save `count` pieces of `later` work on a delivered PR and return their
/// candidate ids. Each URL files one follow-up when accepted.
fn saved_leftovers(count: usize) -> (tempfile::TempDir, WorkDb, String, Vec<String>) {
    let (dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_product(&db);
    let origin = crate::test_support::create_active_chore(&db, &product, "Move the readers");
    let execution = crate::test_support::create_execution_started_now(&db, &origin);
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET status = 'running'", [])
        .unwrap();
    let mut ids = Vec::new();
    let labels = ["report", "export", "cache"];
    for (index, label) in labels.iter().take(count).enumerate() {
        let summary = format!("Leave the {label} readers for later");
        let payload = boss_protocol::DeferredScopeProposalPayload::builder()
            .category(boss_protocol::DeferredScopeCategory::Later)
            .summary(&summary)
            .reason("Kept this PR focused")
            .proposed_outcome(ProposedOutcome::File {
                parts: vec![FollowupPart {
                    title: format!("Move the {label} readers"),
                    brief: format!("Move the {label} readers as described."),
                    fits_one_pr: true,
                }],
            })
            .build();
        let id = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: &format!("defer-{index}"),
            })
            .unwrap()
            .unwrap()
            .proposal
            .applied_ref
            .unwrap();
        ids.push(id);
    }
    db.record_worker_pr_completion(
        &execution,
        LEFT_OUT_PR,
        None,
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .unwrap();
    (dir, db, origin, ids)
}

fn deliver(fixture: &Leftovers) {
    fixture
        .db
        .record_worker_pr_completion(
            &fixture.execution,
            LEFT_OUT_PR,
            None,
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap();
}

fn per_item(answers: &[(&str, &str)]) -> OperatorAnswer {
    OperatorAnswer::PerItemChoice {
        choices: answers
            .iter()
            .map(|(item, choice)| (item.to_string(), choice.to_string()))
            .collect(),
    }
}

/// Live tasks whose `created_via` matches, oldest first.
fn created_via(db: &WorkDb, pattern: &str) -> Vec<Task> {
    created_via_in_conn(&db.connect().unwrap(), pattern)
}

fn created_via_in_conn(conn: &Connection, pattern: &str) -> Vec<Task> {
    let ids = conn
        .prepare("SELECT id FROM tasks WHERE created_via LIKE ?1 AND deleted_at IS NULL ORDER BY rowid")
        .unwrap()
        .query_map([pattern], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    ids.iter().map(|id| query_task(conn, id).unwrap().unwrap()).collect()
}

fn blockers(db: &WorkDb, task: &str) -> Vec<String> {
    db.connect()
        .unwrap()
        .prepare("SELECT prerequisite_id FROM work_item_dependencies WHERE dependent_id = ?1 AND relation = 'blocks'")
        .unwrap()
        .query_map([task], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn saved_later_work_with_no_card_gets_one_whose_three_choices_each_decide_it() {
    let fixture = leftovers();
    let db = &fixture.db;
    assert!(
        db.list_operator_questions(&fixture.origin).unwrap().is_empty(),
        "no card while the PR is still being written"
    );

    deliver(&fixture);

    assert_eq!(
        db.check_left_out_work_before_merge(&fixture.origin).unwrap(),
        LeftOutMergeState::NeedsDecision
    );
    let mut questions = db.list_operator_questions(&fixture.origin).unwrap();
    assert_eq!(questions.len(), 1, "checking again must not raise a second card");
    let question = questions.remove(0).question;
    let OperatorAnswerType::PerItemChoice { items, choices, .. } = &question.answer_type else {
        panic!("expected a per-item card, got {:?}", question.answer_type);
    };
    assert_eq!(choices, &[LEFT_OUT_FILE, LEFT_OUT_DROP, SCOPE_FIX]);
    let recommended: BTreeMap<&str, &str> = items
        .iter()
        .map(|item| (item.id.as_str(), item.recommended_choice.as_deref().unwrap()))
        .collect();
    assert_eq!(recommended[fixture.split.as_str()], LEFT_OUT_FILE);
    assert_eq!(recommended[fixture.dropped.as_str()], LEFT_OUT_DROP);
    assert_eq!(recommended[fixture.plain.as_str()], LEFT_OUT_FILE);
    let split_item = items.iter().find(|item| item.id == fixture.split).unwrap();
    let file_effect = &split_item.scope_deferral.as_ref().unwrap().choice_effects[0];
    assert!(
        file_effect.contains("Move the report readers") && file_effect.contains("Move the export readers"),
        "{file_effect}"
    );
    assert!(created_via(db, "candidate:%").is_empty(), "asking files nothing");

    let answer = per_item(&[
        (&fixture.split, LEFT_OUT_FILE),
        (&fixture.dropped, LEFT_OUT_DROP),
        (&fixture.plain, SCOPE_FIX),
    ]);
    let open_pr = crate::pr_state::StaticPrStateChecker(crate::pr_state::PrOpenState::Open);
    db.answer_operator_question_with(&question.id, answer.clone(), &open_pr)
        .unwrap();

    let filed = created_via(db, "candidate:%");
    let names: Vec<&str> = filed.iter().map(|task| task.name.as_str()).collect();
    assert_eq!(names, ["Move the report readers", "Move the export readers"]);
    assert_eq!(blockers(db, &filed[0].id), std::slice::from_ref(&fixture.origin));
    assert!(blockers(db, &filed[1].id).contains(&filed[0].id));
    assert!(
        filed
            .iter()
            .all(|task| task.status == TaskStatus::Blocked && task.autostart)
    );
    let split = db.get_candidate(&fixture.split).unwrap().unwrap();
    assert_eq!(split.accepted_task_id.as_deref(), Some(filed[0].id.as_str()));
    assert_eq!(db.get_candidate(&fixture.dropped).unwrap().unwrap().state, "rejected");
    assert_eq!(created_via(db, "left-out-fix:%").len(), 1);

    // Answering again changes nothing, and nothing is left to ask.
    let _ = db.answer_operator_question_with(&question.id, answer, &open_pr);
    assert_eq!(created_via(db, "candidate:%").len(), 2);
    assert_eq!(created_via(db, "left-out-fix:%").len(), 1);
    assert_eq!(
        db.check_left_out_work_before_merge(&fixture.origin).unwrap(),
        LeftOutMergeState::Clear
    );
    assert_eq!(db.list_operator_questions(&fixture.origin).unwrap().len(), 1);

    // The first follow-up is released by the merge; the next one still waits.
    db.mark_chore_pr_merged(&fixture.origin, LEFT_OUT_PR).unwrap();
    let filed = created_via(db, "candidate:%");
    assert_ne!(filed[0].status, TaskStatus::Blocked);
    assert_eq!(filed[1].status, TaskStatus::Blocked);
}

#[test]
fn an_answer_interrupted_by_a_restart_files_each_follow_up_once() {
    let fixture = leftovers();
    deliver(&fixture);
    let answer = per_item(&[
        (&fixture.split, LEFT_OUT_FILE),
        (&fixture.dropped, LEFT_OUT_FILE),
        (&fixture.plain, LEFT_OUT_FILE),
    ]);
    let Leftovers { dir, db, origin, .. } = fixture;
    let question_id = db.list_operator_questions(&origin).unwrap()[0].question.id.clone();
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER stop_engine BEFORE UPDATE ON operator_questions
             BEGIN SELECT RAISE(ABORT, 'engine stopped'); END",
        )
        .unwrap();
    db.answer_operator_question(&question_id, answer.clone()).unwrap_err();
    assert!(
        created_via(&db, "candidate:%").is_empty(),
        "filing rolls back with the answer"
    );
    db.connect().unwrap().execute_batch("DROP TRIGGER stop_engine").unwrap();
    drop(db);

    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    db.answer_operator_question(&question_id, answer.clone()).unwrap();
    assert_eq!(created_via(&db, "candidate:%").len(), 4);
    drop(db);

    let db = WorkDb::open_existing(dir.path().join("state.db")).unwrap();
    let _ = db.answer_operator_question(&question_id, answer);
    assert_eq!(created_via(&db, "candidate:%").len(), 4);
}

#[test]
fn with_the_flag_off_nothing_new_is_asked_and_two_choice_cards_answer_as_before() {
    let fixture = leftovers();
    fixture.db.set_left_out_work_outcomes(false).unwrap();
    deliver(&fixture);
    assert_eq!(
        fixture.db.check_left_out_work_before_merge(&fixture.origin).unwrap(),
        LeftOutMergeState::Clear
    );
    assert!(fixture.db.list_operator_questions(&fixture.origin).unwrap().is_empty());

    let mut review = medium_findings(2);
    review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    review.findings[1].severity = ReviewFindingSeverity::High;
    let (db, task, execution, _) = fixture_for_review("left-out-flag-off", &review);
    db.set_left_out_work_outcomes(false).unwrap();
    dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
    dispose(&db, &task, &execution, "f_2", FindingDisposition::RejectedPremise).unwrap();
    let conn = db.connect().unwrap();
    let (owed, titles) = owed_rejections(&conn, &task).unwrap();
    let subject = resolve_question_subject(&conn, &task).unwrap();
    let question = build_decision_question(&owed, &titles, subject);
    drop(conn);
    run_done(&db, &task, &execution, RunDoneOutcome::Blocked, Some(question.clone())).unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "needs owner", &question)
        .unwrap();
    let stored = db.list_operator_questions(&task).unwrap().remove(0).question;
    let OperatorAnswerType::PerItemChoice { choices, .. } = &stored.answer_type else {
        panic!("expected a per-item card, got {:?}", stored.answer_type);
    };
    assert_eq!(choices, &[MIXED_ACCEPT, SCOPE_FIX]);

    // Stored cards keep their meaning when the flag comes back on.
    db.set_left_out_work_outcomes(true).unwrap();
    db.answer_operator_question(&stored.id, per_item(&[("f_1", MIXED_ACCEPT), ("f_2", MIXED_ACCEPT)]))
        .unwrap();
    let rows = db.list_finding_dispositions_for_work_item(&task).unwrap();
    assert!(
        rows.iter()
            .all(|row| row.owner_answer.as_deref() == Some(ANSWER_CONFIRMED))
    );
    assert!(created_via(&db, "candidate:%").is_empty());
}

#[test]
fn split_parts_skip_only_covered_work_and_keep_the_covering_predecessor() {
    let fixture = leftovers();
    let product = query_task(&fixture.db.connect().unwrap(), &fixture.origin)
        .unwrap()
        .unwrap()
        .product_id;
    let covering = fixture
        .db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product)
                .name("Move the report readers")
                .description("Move the report readers as described.")
                .build(),
        )
        .unwrap();
    deliver(&fixture);
    let question = fixture
        .db
        .list_operator_questions(&fixture.origin)
        .unwrap()
        .remove(0)
        .question;
    let OperatorAnswerType::PerItemChoice { items, .. } = &question.answer_type else {
        panic!("expected choices");
    };
    let effect = &items
        .iter()
        .find(|item| item.id == fixture.split)
        .unwrap()
        .scope_deferral
        .as_ref()
        .unwrap()
        .choice_effects[0];
    assert!(
        effect.contains("Already covered by \"Move the report readers\""),
        "{effect}"
    );
    assert!(effect.contains("Files \"Move the export readers\""), "{effect}");
    let answer = per_item(&[
        (&fixture.split, LEFT_OUT_FILE),
        (&fixture.dropped, LEFT_OUT_DROP),
        (&fixture.plain, LEFT_OUT_DROP),
    ]);
    let open = crate::pr_state::StaticPrStateChecker(crate::pr_state::PrOpenState::Open);
    fixture
        .db
        .answer_operator_question_with(&question.id, answer.clone(), &open)
        .unwrap();
    let _ = fixture.db.answer_operator_question_with(&question.id, answer, &open);
    let filed = created_via(&fixture.db, "candidate:%");
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].name, "Move the export readers");
    assert!(blockers(&fixture.db, &filed[0].id).contains(&covering.id));
    assert!(blockers(&fixture.db, &filed[0].id).contains(&fixture.origin));
    assert_eq!(filed[0].status, TaskStatus::Blocked);
}

#[test]
fn dropping_shared_work_records_a_final_decision_for_every_origin() {
    let fixture = leftovers();
    let product = query_task(&fixture.db.connect().unwrap(), &fixture.origin)
        .unwrap()
        .unwrap()
        .product_id;
    let other = crate::test_support::create_active_chore(&fixture.db, &product, "Another PR");
    let mut conn = fixture.db.connect().unwrap();
    conn.execute(
        "INSERT INTO candidate_origins(candidate_id, source_key, work_item_id, chain_root_id, rationale, created_at)
        VALUES (?1, 'deferred-scope:other', ?2, ?2, 'Shared work', ?3)",
        params![fixture.split, other, now_string()],
    )
    .unwrap();
    let saved = crate::candidate_tasks::get_candidate_in_tx(&conn, &fixture.split)
        .unwrap()
        .unwrap();
    let mut parts = crate::left_out_work::candidate_parts(&conn, &saved).unwrap();
    parts[0].fits_one_pr = false;
    crate::left_out_work::store_outcome(&conn, &fixture.split, &ProposedOutcome::File { parts }).unwrap();
    crate::candidate_review::enqueue_candidate_review_in_transaction(&conn, &fixture.split, Some(&fixture.execution))
        .unwrap();
    // An approval persisted before File answers started creating work immediately.
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, 'human')",
        [crate::left_out_filing::approval_key(&fixture.split)],
    )
    .unwrap();
    let approved: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
            [crate::left_out_filing::approval_key(&fixture.split)],
            |row| row.get::<_, bool>(0),
        )
        .unwrap();
    assert!(approved);
    let tx = conn.transaction().unwrap();
    crate::left_out_work::drop_candidate_in_tx(&mut PendingEvents::new(), &tx, &fixture.split, "human").unwrap();
    tx.commit().unwrap();
    let approved: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
            [crate::left_out_filing::approval_key(&fixture.split)],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!approved, "dropping shared work revokes the earlier filing approval");
    let candidate = crate::candidate_tasks::get_candidate_in_tx(&conn, &fixture.split)
        .unwrap()
        .unwrap();
    assert_eq!(candidate.state, "rejected");
    assert!(candidate.owner_final);
    assert_eq!(
        candidate.rejection_reason.as_deref(),
        Some(crate::left_out_work::drop_reason("human"))
    );
    assert_eq!(
        crate::candidate_tasks::candidate_origins_in_tx(&conn, &fixture.split)
            .unwrap()
            .len(),
        2
    );
    assert!(
        crate::candidate_review::enqueue_candidate_review_in_transaction(&conn, &fixture.split, None)
            .unwrap()
            .is_none()
    );
    let intake = crate::candidate_tasks::CandidateIntake::builder()
        .source_key("deferred-scope:again")
        .work_item_id(other)
        .name(candidate.name)
        .description(candidate.description)
        .rationale("Still relevant")
        .build();
    drop(conn);
    assert!(matches!(
        fixture.db.intake_candidate(&intake).unwrap(),
        crate::candidate_tasks::CandidateIntakeOutcome::PreviouslyRejected(_)
    ));
}

#[test]
fn oversized_work_immediately_becomes_a_design_seed_even_with_pending_review() {
    for review_available in [true, false] {
        let fixture = leftovers();
        // Delivery retires the run's queued reviews. Raise this review after
        // delivery, as the background sweep does, before asking for a decision.
        fixture.db.set_left_out_work_outcomes(false).unwrap();
        deliver(&fixture);
        fixture.db.set_left_out_work_outcomes(true).unwrap();
        let conn = fixture.db.connect().unwrap();
        crate::left_out_work::store_outcome(
            &conn,
            &fixture.split,
            &ProposedOutcome::File {
                parts: vec![FollowupPart {
                    title: "Move all remaining readers".into(),
                    brief: "Move the remaining readers in several independently reviewable PRs.".into(),
                    fits_one_pr: false,
                }],
            },
        )
        .unwrap();
        if review_available {
            crate::candidate_review::enqueue_candidate_review_in_transaction(
                &conn,
                &fixture.split,
                Some(&fixture.execution),
            )
            .unwrap();
        }
        drop(conn);
        assert_eq!(
            fixture.db.check_left_out_work_before_merge(&fixture.origin).unwrap(),
            LeftOutMergeState::NeedsDecision
        );
        let question = fixture
            .db
            .list_operator_questions(&fixture.origin)
            .unwrap()
            .remove(0)
            .question;
        let OperatorAnswerType::PerItemChoice { items, .. } = &question.answer_type else {
            panic!("expected per-item choices");
        };
        let effect = &items
            .iter()
            .find(|item| item.id == fixture.split)
            .unwrap()
            .scope_deferral
            .as_ref()
            .unwrap()
            .choice_effects[0];
        assert!(effect.contains("now"));
        assert!(effect.contains("project design seeds"));
        let answer = per_item(&[
            (&fixture.split, LEFT_OUT_FILE),
            (&fixture.dropped, LEFT_OUT_DROP),
            (&fixture.plain, LEFT_OUT_DROP),
        ]);
        let open = crate::pr_state::StaticPrStateChecker(crate::pr_state::PrOpenState::Open);
        fixture
            .db
            .answer_operator_question_with(&question.id, answer, &open)
            .unwrap();
        let tasks = created_via(&fixture.db, "candidate:%");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].kind, TaskKind::Design);
        assert_eq!(tasks[0].status, TaskStatus::Blocked);
        assert!(tasks[0].autostart);
        assert!(blockers(&fixture.db, &tasks[0].id).contains(&fixture.origin));
        assert!(!crate::left_out_filing::has_approval(&fixture.db.connect().unwrap(), &fixture.split).unwrap());
    }
}

#[test]
fn a_design_seed_does_not_move_later_single_pr_parts_into_its_project() {
    let fixture = leftovers();
    let mut conn = fixture.db.connect().unwrap();
    crate::left_out_work::store_outcome(
        &conn,
        &fixture.split,
        &ProposedOutcome::File {
            parts: vec![
                FollowupPart {
                    title: "Design the reader migration".into(),
                    brief: "Split the reader migration into independently reviewable changes.".into(),
                    fits_one_pr: false,
                },
                FollowupPart {
                    title: "Add the reader metric".into(),
                    brief: "Add a regression test and the reader metric.".into(),
                    fits_one_pr: true,
                },
            ],
        },
    )
    .unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = PendingEvents::new();
    crate::left_out_filing::file_candidate_in_tx(&mut pending, &tx, &fixture.split, "human").unwrap();
    crate::left_out_filing::file_candidate_in_tx(&mut pending, &tx, &fixture.split, "human").unwrap();
    tx.commit().unwrap();
    drop(conn);
    let tasks = created_via(&fixture.db, "candidate:%");
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].kind, TaskKind::Design);
    assert!(tasks[0].project_id.is_some());
    assert_eq!(tasks[1].kind, TaskKind::Chore);
    assert!(tasks[1].project_id.is_none(), "the origin has no project");
    assert!(blockers(&fixture.db, &tasks[1].id).contains(&tasks[0].id));
}

#[test]
fn a_covered_oversized_part_does_not_delay_its_uncovered_successor() {
    let fixture = leftovers();
    let (product, mut parts) = {
        let conn = fixture.db.connect().unwrap();
        let candidate = crate::candidate_tasks::get_candidate_in_tx(&conn, &fixture.split)
            .unwrap()
            .unwrap();
        (
            candidate.product_id.clone(),
            crate::left_out_work::candidate_parts(&conn, &candidate).unwrap(),
        )
    };
    let covering = fixture
        .db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product)
                .name(&parts[0].title)
                .description(&parts[0].brief)
                .build(),
        )
        .unwrap();
    parts[0].fits_one_pr = false;
    let expected_title = parts[1].title.clone();
    let mut conn = fixture.db.connect().unwrap();
    crate::left_out_work::store_outcome(&conn, &fixture.split, &ProposedOutcome::File { parts }).unwrap();
    assert!(
        crate::candidate_review::enqueue_candidate_review_in_transaction(
            &conn,
            &fixture.split,
            Some(&fixture.execution)
        )
        .unwrap()
        .is_some()
    );
    let tx = conn.transaction().unwrap();
    let mut pending = PendingEvents::new();
    crate::left_out_filing::file_candidate_in_tx(&mut pending, &tx, &fixture.split, "human").unwrap();
    crate::left_out_filing::file_candidate_in_tx(&mut pending, &tx, &fixture.split, "human").unwrap();
    tx.commit().unwrap();
    drop(conn);
    let filed = created_via(&fixture.db, "candidate:%");
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].name, expected_title);
    assert_eq!(filed[0].status, TaskStatus::Blocked);
    assert!(blockers(&fixture.db, &filed[0].id).contains(&covering.id));
    assert!(blockers(&fixture.db, &filed[0].id).contains(&fixture.origin));
}

#[test]
fn coordinator_cannot_drop_or_raise_work_after_owner_approved_filing() {
    let fixture = leftovers();
    fixture.db.set_left_out_work_outcomes(false).unwrap();
    deliver(&fixture);
    fixture.db.set_left_out_work_outcomes(true).unwrap();
    let conn = fixture.db.connect().unwrap();
    crate::left_out_work::store_outcome(
        &conn,
        &fixture.split,
        &ProposedOutcome::File {
            parts: vec![FollowupPart {
                title: "Move all remaining readers".into(),
                brief: "Move the remaining readers in several independently reviewable PRs.".into(),
                fits_one_pr: false,
            }],
        },
    )
    .unwrap();
    assert!(
        crate::candidate_review::enqueue_candidate_review_in_transaction(
            &conn,
            &fixture.split,
            Some(&fixture.execution),
        )
        .unwrap()
        .is_some()
    );
    // Recover an approval persisted by a version that waited for review.
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, 'human')",
        [crate::left_out_filing::approval_key(&fixture.split)],
    )
    .unwrap();
    assert!(crate::left_out_filing::has_approval(&conn, &fixture.split).unwrap());

    let drop_err = crate::left_out_work::reviewed_outcome(
        &conn,
        &fixture.split,
        boss_protocol::CandidateReviewVerdict::Keep,
        None,
        Some(&ProposedOutcome::Drop {
            reason: "Coordinator wants to drop it".into(),
        }),
    )
    .unwrap_err();
    assert!(
        drop_err.to_string().contains("approved filing"),
        "expected approved-filing refusal, got: {drop_err}"
    );

    let raise_err = crate::left_out_work::reviewed_outcome(
        &conn,
        &fixture.split,
        boss_protocol::CandidateReviewVerdict::Raise,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        raise_err.to_string().contains("approved filing"),
        "expected approved-filing refusal, got: {raise_err}"
    );

    let reject_err = crate::left_out_work::reviewed_outcome(
        &conn,
        &fixture.split,
        boss_protocol::CandidateReviewVerdict::Reject,
        Some(boss_protocol::CandidateRejectReason::TooSmall),
        None,
    )
    .unwrap_err();
    assert!(
        reject_err.to_string().contains("approved filing"),
        "expected approved-filing refusal, got: {reject_err}"
    );

    // Splitting into single-PR parts is accepted and files after commit.
    let split_parts = ProposedOutcome::File {
        parts: vec![
            FollowupPart {
                title: "Move report readers".into(),
                brief: "Move the report readers.".into(),
                fits_one_pr: true,
            },
            FollowupPart {
                title: "Move export readers".into(),
                brief: "Move the export readers.".into(),
                fits_one_pr: true,
            },
        ],
    };
    assert_eq!(
        crate::left_out_work::reviewed_outcome(
            &conn,
            &fixture.split,
            boss_protocol::CandidateReviewVerdict::Keep,
            None,
            Some(&split_parts),
        )
        .unwrap(),
        Some(split_parts)
    );
    assert!(crate::left_out_filing::has_approval(&conn, &fixture.split).unwrap());
}

#[test]
fn paused_product_approval_does_not_block_unrelated_delivery_or_merge() {
    let fixture = leftovers();
    let conn = fixture.db.connect().unwrap();
    conn.execute(
        "UPDATE candidate_tasks SET state = 'kept' WHERE id = ?1",
        [&fixture.split],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, 'human')",
        [crate::left_out_filing::approval_key(&fixture.split)],
    )
    .unwrap();
    conn.execute(
        "UPDATE products SET status = 'paused' WHERE id = (SELECT product_id FROM tasks WHERE id = ?1)",
        [&fixture.origin],
    )
    .unwrap();
    drop(conn);
    let product = crate::test_support::create_product(&fixture.db);
    let other = crate::test_support::create_active_chore(&fixture.db, &product, "Unrelated delivery");
    let execution = crate::test_support::create_execution_started_now(&fixture.db, &other);
    fixture
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&execution],
        )
        .unwrap();
    fixture
        .db
        .record_worker_pr_completion(
            &execution,
            LEFT_OUT_PR,
            None,
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap();
    let observed = fixture.db.observe_chore_pr_merged(&other, LEFT_OUT_PR).unwrap();
    assert!(observed.completed_task.is_some());
    let conn = fixture.db.connect().unwrap();
    assert!(crate::left_out_filing::has_approval(&conn, &fixture.split).unwrap());
    assert!(created_via_in_conn(&conn, "candidate:%").is_empty());
}

#[test]
fn failed_legacy_approval_rolls_back_its_tasks_and_keeps_other_approvals() {
    let fixture = leftovers();
    let conn = fixture.db.connect().unwrap();
    for id in [&fixture.split, &fixture.plain] {
        conn.execute("UPDATE candidate_tasks SET state = 'kept' WHERE id = ?1", [id])
            .unwrap();
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, 'human')",
            [crate::left_out_filing::approval_key(id)],
        )
        .unwrap();
    }
    crate::left_out_work::store_outcome(
        &conn,
        &fixture.plain,
        &ProposedOutcome::File {
            parts: vec![FollowupPart {
                title: "Cover the empty case".into(),
                brief: "Test an empty report".into(),
                fits_one_pr: true,
            }],
        },
    )
    .unwrap();
    // Fail the second insert after the first part has been staged.
    conn.execute_batch("CREATE TEMP TRIGGER reject_export BEFORE INSERT ON tasks WHEN NEW.name = 'Move the export readers' BEGIN SELECT RAISE(ABORT, 'injected filing failure'); END;").unwrap();
    crate::left_out_filing::cancel_approval(&conn, &fixture.plain).unwrap();
    let mut failed_events = PendingEvents::new();
    crate::left_out_filing::file_ready_in_tx(&conn, &mut failed_events).unwrap();
    assert!(failed_events.is_empty(), "rolled-back tasks must publish no events");
    assert!(created_via_in_conn(&conn, "candidate:%").is_empty());
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, 'human')",
        [crate::left_out_filing::approval_key(&fixture.plain)],
    )
    .unwrap();
    let mut pending = PendingEvents::new();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    crate::left_out_filing::file_ready_in_tx(&conn, &mut pending).unwrap();
    conn.execute_batch("COMMIT").unwrap();
    assert!(crate::left_out_filing::has_approval(&conn, &fixture.split).unwrap());
    assert!(!crate::left_out_filing::has_approval(&conn, &fixture.plain).unwrap());
    let tasks = created_via_in_conn(&conn, "candidate:%");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "Cover the empty case");
    assert!(
        crate::candidate_tasks::get_candidate_in_tx(&conn, &fixture.split)
            .unwrap()
            .unwrap()
            .accepted_task_id
            .is_none()
    );
}

#[test]
fn leftover_card_wording_and_bulk_labels_follow_the_saved_item_count() {
    let cases: [(usize, Vec<String>, &str); 2] = [
        (
            1,
            Vec::new(),
            "Pick what happens to the item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.",
        ),
        (
            2,
            vec!["File all".into(), "Drop all".into(), SCOPE_BULK_FIX_ALL.into()],
            "Pick what happens to each item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.",
        ),
    ];
    for (count, expected_bulk, expected_explanation) in cases {
        let (_dir, db, origin, ids) = saved_leftovers(count);
        assert_eq!(
            db.check_left_out_work_before_merge(&origin).unwrap(),
            LeftOutMergeState::NeedsDecision
        );
        let questions = db.list_operator_questions(&origin).unwrap();
        assert_eq!(questions.len(), 1);
        let question = &questions[0].question;
        let OperatorAnswerType::PerItemChoice { items, bulk_labels, .. } = &question.answer_type else {
            panic!("expected a per-item card, got {:?}", question.answer_type);
        };
        assert_eq!(items.len(), count);
        let mut item_ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        item_ids.sort_unstable();
        let mut expected_ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        expected_ids.sort_unstable();
        assert_eq!(item_ids, expected_ids);
        assert_eq!(bulk_labels, &expected_bulk);
        assert_eq!(question.explanation, expected_explanation);
    }
}

#[test]
fn one_item_left_out_card_accepts_a_bare_choice_answer() {
    let (_dir, db, origin, ids) = saved_leftovers(1);
    assert_eq!(
        db.check_left_out_work_before_merge(&origin).unwrap(),
        LeftOutMergeState::NeedsDecision
    );
    let question = db.list_operator_questions(&origin).unwrap().remove(0).question;
    let open_pr = crate::pr_state::StaticPrStateChecker(crate::pr_state::PrOpenState::Open);
    db.answer_operator_question_with(
        &question.id,
        OperatorAnswer::MultipleChoice {
            value: LEFT_OUT_FILE.into(),
        },
        &open_pr,
    )
    .unwrap();
    let filed = created_via(&db, "candidate:%");
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].name, "Move the report readers");
    let candidate = db.get_candidate(&ids[0]).unwrap().unwrap();
    assert_eq!(candidate.accepted_task_id.as_deref(), Some(filed[0].id.as_str()));
}

#[test]
fn open_left_out_cards_are_normalized_on_read() {
    let plural = "Pick what happens to each item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";
    let singular = "Pick what happens to the item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";
    let cases: [(usize, Vec<String>, &str); 2] = [
        (1, Vec::new(), singular),
        (
            2,
            vec!["File all".into(), "Drop all".into(), SCOPE_BULK_FIX_ALL.into()],
            plural,
        ),
    ];
    for (count, expected_bulk, expected_explanation) in cases {
        let (_dir, db, origin, _ids) = saved_leftovers(count);
        assert_eq!(
            db.check_left_out_work_before_merge(&origin).unwrap(),
            LeftOutMergeState::NeedsDecision
        );
        let question = db.list_operator_questions(&origin).unwrap().remove(0).question;
        let mut old = question.clone();
        let OperatorAnswerType::PerItemChoice { bulk_labels, .. } = &mut old.answer_type else {
            panic!("expected a per-item card, got {:?}", old.answer_type);
        };
        *bulk_labels = vec!["File all".into(), "Drop all".into(), SCOPE_BULK_FIX_ALL.into()];
        old.explanation = plural.into();
        let stored = OperatorQuestion {
            text: old.text,
            answer_type: old.answer_type,
            explanation: old.explanation,
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
                rusqlite::params![question.id, serde_json::to_string(&stored).unwrap()],
            )
            .unwrap();

        let updated = db.list_operator_questions(&origin).unwrap().remove(0).question;
        let OperatorAnswerType::PerItemChoice { items, bulk_labels, .. } = &updated.answer_type else {
            panic!("expected a per-item card, got {:?}", updated.answer_type);
        };
        assert_eq!(items.len(), count);
        assert_eq!(bulk_labels, &expected_bulk);
        assert_eq!(updated.explanation, expected_explanation);
    }
}

#[test]
fn normalize_card_keeps_brief_notice_when_replacing_intro() {
    let plural = "Pick what happens to each item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";
    let singular = "Pick what happens to the item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";
    let mut answer_type = OperatorAnswerType::PerItemChoice {
        items: vec![OperatorChoiceItem::plain("C1", "Byte-level stall timeout missing")],
        choices: vec![LEFT_OUT_FILE.into(), LEFT_OUT_DROP.into(), SCOPE_FIX.into()],
        bulk_labels: vec!["File all".into(), "Drop all".into(), SCOPE_BULK_FIX_ALL.into()],
        subject: None,
    };
    let mut explanation = format!("The original brief required this: C1.\n\n{plural}");
    crate::left_out_work::normalize_card(&mut answer_type, &mut explanation);
    let OperatorAnswerType::PerItemChoice { bulk_labels, .. } = &answer_type else {
        panic!("expected a per-item card, got {answer_type:?}");
    };
    assert!(bulk_labels.is_empty());
    assert_eq!(
        explanation,
        format!("The original brief required this: C1.\n\n{singular}")
    );
}

#[test]
fn open_left_out_finding_card_keeps_brief_notice_on_read_and_answer() {
    let review = ReviewResult {
        pr_url: "https://github.com/org/repo/pull/42".into(),
        head_sha: "cafebabe".into(),
        summary: "One deferral.".into(),
        revision_warranted: true,
        findings: vec![
            ReviewFinding::builder()
                .id("C1")
                .sources(vec!["claude_reviewer".into()])
                .severity(ReviewFindingSeverity::High)
                .category(ReviewFindingCategory::DeferredScope)
                .file("src/lib.rs")
                .title("Byte-level stall timeout missing")
                .detail("Skipped stall timeout.")
                .confidence(ReviewFindingConfidence::High)
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("Cite mono#3780 and src/lib.rs:42.")
                .build(),
        ],
        regression_check: RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    };
    let (db, task, execution, _) = fixture_for_review("left-out-brief-notice", &review);
    db.set_left_out_work_outcomes(true).unwrap();
    let rev = query_task(&db.connect().unwrap(), &task).unwrap().unwrap();
    let parent_id = rev.parent_task_id.unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = ?2 WHERE id = ?1",
            rusqlite::params![
                parent_id,
                "Implement release upload with a byte-level stall timeout so hung transfers abort."
            ],
        )
        .unwrap();
    dispose(&db, &task, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();

    let conn = db.connect().unwrap();
    let (owed, titles) = owed_rejections(&conn, &task).unwrap();
    let subject = resolve_question_subject(&conn, &task).unwrap();
    let question = build_decision_question(&owed, &titles, subject);
    let question = crate::left_out_work::offer_outcomes(&conn, question).unwrap();
    drop(conn);

    run_done(&db, &task, &execution, RunDoneOutcome::Blocked, Some(question.clone())).unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "needs owner", &question)
        .unwrap();

    let expected_intro = "Pick what happens to the item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";
    let expected_explanation = format!("The original brief required this: C1.\n\n{expected_intro}");
    let plural = "Pick what happens to each item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";

    let open = db.list_operator_questions(&task).unwrap().remove(0).question;
    let mut old = open.clone();
    let OperatorAnswerType::PerItemChoice { bulk_labels, .. } = &mut old.answer_type else {
        panic!("expected a per-item card, got {:?}", old.answer_type);
    };
    *bulk_labels = vec!["File all".into(), "Drop all".into(), SCOPE_BULK_FIX_ALL.into()];
    old.explanation = format!("The original brief required this: C1.\n\n{plural}");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
            rusqlite::params![
                open.id,
                serde_json::to_string(&OperatorQuestion {
                    text: old.text,
                    answer_type: old.answer_type,
                    explanation: old.explanation,
                })
                .unwrap()
            ],
        )
        .unwrap();

    let open = db.list_operator_questions(&task).unwrap().remove(0).question;
    let OperatorAnswerType::PerItemChoice { items, bulk_labels, .. } = &open.answer_type else {
        panic!("expected a per-item card, got {:?}", open.answer_type);
    };
    assert_eq!(items.len(), 1);
    assert!(bulk_labels.is_empty());
    assert_eq!(open.explanation, expected_explanation);

    db.answer_operator_question(&open.id, per_item(&[("C1", LEFT_OUT_DROP)]))
        .unwrap();
    let stored_json: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT question_json FROM operator_questions WHERE id = ?1",
            rusqlite::params![open.id],
            |row| row.get(0),
        )
        .unwrap();
    let stored: OperatorQuestion = serde_json::from_str(&stored_json).unwrap();
    assert_eq!(stored.explanation, expected_explanation);
}
