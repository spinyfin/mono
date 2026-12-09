use super::tests::{
    decision, dispose, high_deferred_scope, medium_findings, reject, run_done, run_done_with_key, triggered,
};
use super::*;
use crate::WorkItem;
use crate::finding_dispositions::tests::{fixture_for_review, fixture_with_revision};
use boss_pr_review::{
    RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingResolution,
    ReviewResult,
};
use boss_protocol::{
    FindingDispositionProposalPayload, OperatorAnswer, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion,
    OperatorQuestionView, ProposalKind, RunDoneOutcome, RunDoneProposalPayload,
};

fn resume_execution(db: &WorkDb, task: &str) -> String {
    let id = next_id("exec");
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [task])
        .unwrap();
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
         VALUES (?1, ?2, 'revision_implementation', 'running', 'https://github.com/org/repo', ?3)",
        params![id, task, now_string()],
    )
    .unwrap();
    id
}

/// Every follow-up the engine or a worker filed on the chain of `task`.
fn followups(db: &WorkDb, task: &str) -> Vec<Task> {
    let conn = db.connect().unwrap();
    let (root, _) = chain_task_ids(&conn, task).unwrap();
    chain_followups(&conn, &root).unwrap()
}

/// Leave the recorded scope dispositions with nothing scheduled to do the work.
fn drop_scope_followups(db: &WorkDb) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'archived' WHERE created_via LIKE 'deferred-scope:%'",
            [],
        )
        .unwrap();
}

fn dispose_citing(db: &WorkDb, task: &str, execution: &str, finding_id: &str, cited: &str) {
    let payload = serde_json::to_string(&FindingDispositionProposalPayload {
        finding_id: finding_id.into(),
        disposition: FindingDisposition::ScopeDisposition,
        evidence: format!("Left to {cited}; see mono#3780 and src/lib.rs:42."),
    })
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: execution,
        work_item_id: task,
        kind: ProposalKind::FindingDisposition,
        payload_json: &payload,
        idempotency_key: &format!("dispose-{execution}-{finding_id}-citing"),
    })
    .unwrap()
    .unwrap();
}

#[test]
fn upgrade_recovers_answers_for_legacy_duplicate_proposals_without_crossing_prs() {
    let review = medium_findings(1);
    let (db, task, execution, _) = fixture_for_review("upgrade-answers", &review);
    dispose(&db, &task, &execution, "f_1", FindingDisposition::AlreadyHandled).unwrap();
    let conn = db.connect().unwrap();
    conn.execute("UPDATE pr_review_finding_dispositions SET owner_answer = 'confirmed', owner_answered_at = '100', confirmation_question_id = 'original-question'", []).unwrap();
    for (id, pr) in [
        ("duplicate", "https://github.com/org/repo/pull/42"),
        ("other_pr", "https://github.com/org/repo/pull/43"),
    ] {
        conn.execute("INSERT INTO pr_review_finding_dispositions (id, proposal_id, work_item_id, pr_url, review_round, finding_id, severity, disposition, evidence, triggered_confirmation, created_at, updated_at)
            SELECT ?1, ?1, work_item_id, ?2, review_round, finding_id, severity, disposition, evidence, 1, created_at, updated_at FROM pr_review_finding_dispositions WHERE proposal_id != 'duplicate' AND proposal_id != 'other_pr'", params![id, pr]).unwrap();
    }
    // Reconstruct the pre-migration schema, then exercise the real migration.
    conn.execute("INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
        VALUES ('duplicate-question', ?1, ?2, 'duplicate-proposal', '{}', 'open', '101')", params![task, execution]).unwrap();
    conn.execute("UPDATE pr_review_finding_dispositions SET confirmation_question_id = 'duplicate-question' WHERE id = 'duplicate'", []).unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id = ?1",
        [&task],
    )
    .unwrap();
    conn.execute_batch("DROP INDEX pr_review_finding_identity_idx; ALTER TABLE pr_review_finding_dispositions DROP COLUMN finding_snapshot;").unwrap();
    crate::finding_identity::migrate(&conn).unwrap();
    crate::finding_identity::migrate(&conn).unwrap();
    let answer = |id: &str| {
        conn.query_row(
            "SELECT owner_answer FROM pr_review_finding_dispositions WHERE id = ?1",
            [id],
            |r| r.get::<_, Option<String>>(0),
        )
        .unwrap()
    };
    assert_eq!(answer("duplicate").as_deref(), Some(ANSWER_CONFIRMED));
    assert_eq!(answer("other_pr"), None);
    let question_status: String = conn
        .query_row(
            "SELECT status FROM operator_questions WHERE id = 'duplicate-question'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        question_status, "withdrawn",
        "retire duplicate questions without fabricating an answer"
    );
    assert_eq!(query_task(&conn, &task).unwrap().unwrap().status, TaskStatus::Todo);
    let identity: String = conn
        .query_row(
            "SELECT finding_snapshot FROM pr_review_finding_dispositions WHERE id = 'duplicate'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute("UPDATE tasks SET description = replace(description, 'Detail.', 'New evidence: different behavior') WHERE id = ?1", [&task]).unwrap();
    crate::finding_identity::migrate(&conn).unwrap();
    let retained: String = conn
        .query_row(
            "SELECT finding_snapshot FROM pr_review_finding_dispositions WHERE id = 'duplicate'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        identity, retained,
        "an upgrade must never rebind an existing answer to changed content"
    );
}

#[test]
fn answered_scope_and_mixed_findings_survive_redispatch_and_repeated_proposals() {
    // One scope finding, and the two-scope/four-rejection review shape.
    for count in [1, 6] {
        let mut review = medium_findings(count);
        for finding in review.findings.iter_mut().take(if count == 1 { 1 } else { 2 }) {
            finding.required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
            finding.resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
        }
        let (db, task, execution, pr) = fixture_for_review("redispatch", &review);
        for finding in &review.findings {
            dispose(
                &db,
                &task,
                &execution,
                finding.id.as_deref().unwrap(),
                if finding.required_resolution.is_some() {
                    FindingDisposition::ScopeDisposition
                } else {
                    FindingDisposition::AlreadyHandled
                },
            )
            .unwrap();
        }
        let conn = db.connect().unwrap();
        let (owed, titles) = owed_rejections(&conn, &task).unwrap();
        let subject = resolve_question_subject(&conn, &task).unwrap();
        let question = build_decision_question(&owed, &titles, subject);
        drop(conn);
        run_done(&db, &task, &execution, RunDoneOutcome::Blocked, Some(question.clone())).unwrap();
        db.record_worker_awaiting_operator_answer(&execution, "needs owner", &question)
            .unwrap();
        let question_id = db.list_operator_questions(&task).unwrap()[0].question.id.clone();
        let accept_label = if count == 1 { SCOPE_ACCEPT } else { MIXED_ACCEPT };
        db.answer_operator_question(
            &question_id,
            OperatorAnswer::PerItemChoice {
                choices: review
                    .findings
                    .iter()
                    .map(|finding| {
                        (
                            finding.id.clone().expect("fixture findings have ids"),
                            accept_label.to_owned(),
                        )
                    })
                    .collect(),
            },
        )
        .unwrap();
        let resumed = resume_execution(&db, &task);
        for finding in &review.findings {
            dispose(
                &db,
                &task,
                &resumed,
                finding.id.as_deref().unwrap(),
                if finding.required_resolution.is_some() {
                    FindingDisposition::ScopeDisposition
                } else {
                    FindingDisposition::AlreadyHandled
                },
            )
            .unwrap();
        }
        let rows = db.list_finding_dispositions_for_work_item(&task).unwrap();
        assert_eq!(rows.len(), count * 2);
        assert!(rows.iter().all(|row| row.pr_url.as_deref() == Some(&pr)
            && row.owner_answer.as_deref() == Some(ANSWER_CONFIRMED)
            && row.confirmation_question_id.as_deref() == Some(&question_id)));
        let conn = db.connect().unwrap();
        for outcome in [RunDoneOutcome::Delivered, RunDoneOutcome::NoChangesNeeded] {
            assert_eq!(refuse_unconfirmed_finish(&conn, &resumed, outcome, None).unwrap(), None);
        }
        let refusal = refuse_unconfirmed_finish(&conn, &resumed, RunDoneOutcome::Blocked, Some(&question))
            .unwrap()
            .expect("a duplicate confirmation must be refused explicitly");
        assert!(refusal.contains("No finding confirmation is owed"));
        drop(conn);
        db.record_worker_failure_with_basis(
            &resumed,
            "GitHub mergeability unavailable",
            boss_protocol::WorkerFailureBasis::DeliveredWithoutPr,
        )
        .unwrap();
        db.reconcile_stale_attention_signals().unwrap();
        assert_eq!(db.list_operator_questions(&task).unwrap().len(), 1);

        // A later review of unchanged content also inherits the decision.
        let conn = db.connect().unwrap();
        conn.execute("INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_at, updated_at)
            SELECT 'next_revision', product_id, kind, name, description, 'active', id, created_at, updated_at FROM tasks WHERE id = ?1", [&task]).unwrap();
        drop(conn);
        let next = resume_execution(&db, "next_revision");
        dispose(&db, "next_revision", &next, "f_1", FindingDisposition::ScopeDisposition).unwrap();
        assert_eq!(
            db.list_finding_dispositions_for_work_item("next_revision").unwrap()[0]
                .owner_answer
                .as_deref(),
            Some(ANSWER_CONFIRMED)
        );

        // New evidence changes the finding identity and requires a fresh answer.
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET description = replace(description, 'Detail.', 'New evidence: changed implementation at src/lib.rs:42.') WHERE id = 'next_revision'", []).unwrap();
        drop(conn);
        let changed = resume_execution(&db, "next_revision");
        dispose(
            &db,
            "next_revision",
            &changed,
            "f_1",
            FindingDisposition::ScopeDisposition,
        )
        .unwrap();
        assert!(
            refuse_unconfirmed_finish(&db.connect().unwrap(), &changed, RunDoneOutcome::Delivered, None)
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn pending_scope_does_not_trigger_a_below_majority_rejection_in_either_order() {
    for scope_first in [true, false] {
        let mut review = medium_findings(3);
        review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
        review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
        let (db, task, execution, _) = fixture_for_review("scope-order", &review);
        let scope = ("f_1", FindingDisposition::ScopeDisposition);
        let rejection = ("f_2", FindingDisposition::RejectedPremise);
        for (id, disposition) in if scope_first {
            [scope, rejection]
        } else {
            [rejection, scope]
        } {
            dispose(&db, &task, &execution, id, disposition).unwrap();
        }
        let mut flags = triggered(&db, &task);
        flags.sort();
        assert_eq!(flags, vec![("f_1".into(), true), ("f_2".into(), false)]);
        let conn = db.connect().unwrap();
        let (owed, titles) = owed_rejections(&conn, &task).unwrap();
        let subject = resolve_question_subject(&conn, &task).unwrap();
        let question = build_decision_question(&owed, &titles, subject);
        drop(conn);
        run_done(&db, &task, &execution, RunDoneOutcome::Blocked, Some(question.clone())).unwrap();
        db.record_worker_awaiting_operator_answer(&execution, "needs owner", &question)
            .unwrap();
        let question = &db.list_operator_questions(&task).unwrap()[0].question;
        db.answer_operator_question(
            &question.id,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("f_1".into(), SCOPE_ACCEPT.into())]),
            },
        )
        .unwrap();
        let rows = db.list_finding_dispositions_for_work_item(&task).unwrap();
        let rejection = rows.iter().find(|r| r.finding_id == "f_2").unwrap();
        assert_eq!(rejection.owner_answer, None);
        assert_eq!(rejection.confirmation_question_id, None);
        let report = db.finding_disposition_report(&Default::default()).unwrap();
        assert_eq!(report.stats.confirmations.raised, 0);
    }
}

#[test]
fn mixed_decision_names_scope_and_rejections_and_renders_clean_details() {
    let mut review = medium_findings(2);
    review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
    review.findings[0].detail = "Production calibration snapshot requires live production database metrics.".into();
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    review.findings[1].severity = ReviewFindingSeverity::High;
    review.findings[1].title = "Add a test for edge case".into();
    let (db, task, execution, _) = fixture_for_review("mixed", &review);
    dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
    dispose(&db, &task, &execution, "f_2", FindingDisposition::RejectedPremise).unwrap();
    let conn = db.connect().unwrap();
    let (owed, titles) = owed_rejections(&conn, &task).unwrap();
    let subject = resolve_question_subject(&conn, &task).unwrap();
    let question = build_decision_question(&owed, &titles, subject);
    assert_eq!(
        question.text,
        "Proceed on #42 without these changes: Finding 1; Add a test for edge case?"
    );
    let OperatorAnswerType::PerItemChoice { items, choices, .. } = &question.answer_type else {
        panic!(
            "mixed owed findings must be a per-item card, got {:?}",
            question.answer_type
        );
    };
    assert_eq!(choices, &[MIXED_ACCEPT, SCOPE_FIX]);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, "f_1");
    assert_eq!(items[0].detail.as_deref(), Some("Proposed as deferred scope."));
    assert!(
        items[0]
            .summary
            .as_deref()
            .is_some_and(|s| s.starts_with("Proposed deferral: ")),
        "{:?}",
        items[0].summary
    );
    assert_eq!(items[0].recommended_choice.as_deref(), Some(MIXED_ACCEPT));
    assert_eq!(items[1].id, "f_2");
    assert_eq!(items[1].detail.as_deref(), Some("Rejected as rejected_premise."));
    assert!(
        items[1]
            .summary
            .as_deref()
            .is_some_and(|s| s.starts_with("Rejected (rejected_premise): ")),
        "{:?}",
        items[1].summary
    );
    assert_eq!(items[1].recommendation.as_deref(), Some("No recommendation."));
    assert_eq!(items[1].recommended_choice, None);
    assert!(
        question
            .explanation
            .contains("leaves it to a follow-up that starts once this PR merges")
    );
    assert!(!question.explanation.contains("**Finding id:**"));
    assert!(!question.explanation.contains("Review summary"));
}

#[test]
fn superseded_legacy_scope_revision_stays_in_review() {
    let mut review = medium_findings(3);
    review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    let (db, task, execution, _) = fixture_for_review("historical", &review);
    dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&execution],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&task])
        .unwrap();
    conn.execute("INSERT INTO tasks (id, product_id, name, description, kind, status, parent_task_id, created_at, updated_at)
        SELECT 'newer_revision', product_id, 'Newer revision', '', 'revision', 'in_review', id, created_at, updated_at FROM tasks WHERE id = ?1", [&task]).unwrap();
    drop(conn);
    db.reconcile_stale_attention_signals().unwrap();
    assert!(db.list_operator_questions(&task).unwrap().is_empty());
    assert_eq!(
        query_task(&db.connect().unwrap(), &task).unwrap().unwrap().status,
        TaskStatus::InReview
    );
}

#[test]
fn scope_capture_fixture_is_generated_from_the_decision() {
    let owed = vec![OwedRejection {
        finding_id: "C2".into(),
        severity: "medium".into(),
        disposition: "scope_disposition".into(),
        evidence: "The parser changes are handled separately in mono#4200, src/parser.rs:42.".into(),
        review_round: 1,
    }];
    let findings = parse_revision_findings(
        "### [medium] Missing empty-input coverage\n**Finding id:** `C2`\n**File:** `src/parser.rs`\n\nAdd a test for the empty-input branch in src/parser.rs.\n\n**Review summary:** Summary must not appear.",
    );
    let titles = findings.into_iter().map(|f| (f.id.clone(), f)).collect();
    let decision = build_decision_question(
        &owed,
        &titles,
        Some(OperatorQuestionSubject {
            pr_number: Some(4200),
            pr_url: Some("https://github.com/spinyfin/mono/pull/4200".into()),
            work_item_id: Some("rev_1".into()),
            work_item_name: Some("PR review revision".into()),
        }),
    );
    let OperatorAnswerType::PerItemChoice {
        items,
        choices,
        bulk_labels,
        ..
    } = &decision.answer_type
    else {
        panic!("expected structured per-item scope decision");
    };
    assert_eq!(choices, &[SCOPE_ACCEPT, SCOPE_FIX]);
    assert_eq!(bulk_labels, &[SCOPE_BULK_ACCEPT_ALL, SCOPE_BULK_FIX_ALL]);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "C2");
    assert_eq!(items[0].severity.as_deref(), Some("medium"));
    assert_eq!(items[0].label, "Missing empty-input coverage");
    assert_eq!(
        items[0].summary.as_deref(),
        Some("Add a test for the empty-input branch in src/parser.rs.")
    );
    assert_eq!(
        items[0].evidence.as_deref(),
        Some("The parser changes are handled separately in mono#4200, src/parser.rs:42.")
    );
    assert_eq!(items[0].recommended_choice.as_deref(), Some(SCOPE_FIX));
    assert!(!decision.explanation.contains("Summary must not appear"));
    if let Ok(dir) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        std::fs::write(
            std::path::Path::new(&dir).join("scope-decision.json"),
            serde_json::to_string_pretty(&decision).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn recovery_waits_for_a_live_review_on_the_family_root() {
    let mut review = medium_findings(3);
    review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    let (db, task, execution, _) = fixture_for_review("live-family", &review);
    dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&execution],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&task])
        .unwrap();
    conn.execute(
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at)
        SELECT 'live_review', parent_task_id, 'pr_review', 'running', 'https://github.com/org/repo', created_at, created_at FROM tasks WHERE id = ?1",
        [&task],
    )
    .unwrap();
    drop(conn);
    db.reconcile_stale_attention_signals().unwrap();
    assert!(db.list_operator_questions(&task).unwrap().is_empty());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = 'live_review'",
            [],
        )
        .unwrap();
    db.reconcile_stale_attention_signals().unwrap();
    assert_eq!(db.list_operator_questions(&task).unwrap().len(), 1);
}

#[test]
fn one_bad_recovery_does_not_stop_cleanup_or_other_families() {
    let mut review = medium_findings(3);
    review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    let (db, task, execution, _) = fixture_for_review("bad-recovery", &review);
    dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&execution],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET name = 'Bad recovery', status = 'in_review' WHERE id = ?1",
        [&task],
    )
    .unwrap();
    conn.execute("INSERT INTO tasks (id, product_id, kind, name, description, status, pr_url, created_at, updated_at)
        SELECT 'task_good_root', product_id, 'chore', 'Good root', '', 'in_review', 'https://github.com/org/repo/pull/43', created_at, updated_at FROM tasks WHERE id = ?1", [&task]).unwrap();
    conn.execute("INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_at, updated_at)
        SELECT 'task_good_revision', product_id, kind, 'Good revision', description, status, 'task_good_root', created_at, updated_at FROM tasks WHERE id = ?1", [&task]).unwrap();
    conn.execute("INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at)
        SELECT 'good_execution', 'task_good_revision', kind, status, repo_remote_url, created_at, started_at FROM work_executions WHERE id = ?1", [&execution]).unwrap();
    conn.execute("INSERT INTO pr_review_finding_dispositions (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence, triggered_confirmation, created_at, updated_at)
        SELECT 'good_disposition', 'good_proposal', 'task_good_revision', finding_id, severity, disposition, evidence, triggered_confirmation, created_at, updated_at FROM pr_review_finding_dispositions WHERE work_item_id = ?1", [&task]).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_one_recovery BEFORE UPDATE OF status ON tasks
        WHEN OLD.name = 'Bad recovery' AND NEW.status = 'blocked'
        BEGIN SELECT RAISE(ABORT, 'injected recovery failure'); END;",
    )
    .unwrap();
    let root = chain_helpers::chain_root(&conn, &task).unwrap();
    drop(conn);
    db.file_merged_unsupported_base_attention(&root, "https://github.com/org/repo/pull/44", "feature/parent")
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/org/repo/pull/45' WHERE id = ?1",
            [&root],
        )
        .unwrap();
    assert_eq!(db.reconcile_stale_attention_signals().unwrap().attentions_resolved, 1);
    assert!(db.list_operator_questions(&task).unwrap().is_empty());
    assert_eq!(db.list_operator_questions("task_good_revision").unwrap().len(), 1);
    assert_eq!(
        query_task(&db.connect().unwrap(), &task).unwrap().unwrap().status,
        TaskStatus::InReview
    );
    db.reconcile_stale_attention_signals().unwrap();
    assert_eq!(db.list_operator_questions("task_good_revision").unwrap().len(), 1);
}

#[test]
fn owner_decisions_refuse_overturned_and_different_dispositions_on_retry() {
    for missing_pr in [false, true] {
        for overturn in [false, true] {
            let (db, task, execution, _) = fixture_for_review("decision-refusal", &medium_findings(1));
            if missing_pr {
                db.connect()
                    .unwrap()
                    .execute("UPDATE tasks SET pr_url = NULL", [])
                    .unwrap();
            }
            dispose(&db, &task, &execution, "f_1", FindingDisposition::AlreadyHandled).unwrap();
            let conn = db.connect().unwrap();
            let (owed, titles) = owed_rejections(&conn, &task).unwrap();
            let question = build_decision_question(&owed, &titles, None);
            drop(conn);
            run_done(&db, &task, &execution, RunDoneOutcome::Blocked, Some(question.clone())).unwrap();
            db.record_worker_awaiting_operator_answer(&execution, "needs owner", &question)
                .unwrap();
            let question_id = db.list_operator_questions(&task).unwrap()[0].question.id.clone();
            db.answer_operator_question(
                &question_id,
                OperatorAnswer::MultipleChoice {
                    value: if overturn {
                        OVERTURN_REJECTIONS
                    } else {
                        CONFIRM_REJECTIONS
                    }
                    .into(),
                },
            )
            .unwrap();
            let resumed = resume_execution(&db, &task);
            let proposed = if overturn {
                FindingDisposition::AlreadyHandled
            } else {
                FindingDisposition::NotReproducible
            };
            let err = dispose(&db, &task, &resumed, "f_1", proposed).unwrap_err();
            let expected = if overturn {
                "overturned the disposition"
            } else {
                "different disposition `not_reproducible`"
            };
            assert!(err.contains(expected), "{err}");
            assert_eq!(db.list_finding_dispositions_for_work_item(&task).unwrap().len(), 1);
            assert!(owed_rejections(&db.connect().unwrap(), &task).unwrap().0.is_empty());
            if !missing_pr {
                db.connect().unwrap().execute("INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_at, updated_at)
                    SELECT 'later_revision', product_id, kind, name, description, 'active', id, created_at, updated_at FROM tasks WHERE id = ?1", [&task]).unwrap();
                let later = resume_execution(&db, "later_revision");
                let err = dispose(&db, "later_revision", &later, "f_1", proposed).unwrap_err();
                assert!(err.contains(expected), "{err}");
                assert!(
                    db.list_finding_dispositions_for_work_item("later_revision")
                        .unwrap()
                        .is_empty()
                );
                assert!(
                    owed_rejections(&db.connect().unwrap(), "later_revision")
                        .unwrap()
                        .0
                        .is_empty()
                );
            }
        }
    }
}

#[test]
fn upgrade_does_not_bind_an_ambiguous_legacy_finding() {
    let (db, task, execution, _) = fixture_for_review("ambiguous-upgrade", &medium_findings(1));
    dispose(&db, &task, &execution, "f_1", FindingDisposition::AlreadyHandled).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET description = description || char(10) || description WHERE id = ?1",
        [&task],
    )
    .unwrap();
    conn.execute("UPDATE pr_review_finding_dispositions SET finding_snapshot = NULL", [])
        .unwrap();
    crate::finding_identity::migrate(&conn).unwrap();
    let snapshot: Option<String> = conn
        .query_row("SELECT finding_snapshot FROM pr_review_finding_dispositions", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(snapshot, None, "ambiguous content cannot identify the owner's finding");
}

fn presented_choices(question: &OperatorQuestionView) -> Vec<String> {
    let OperatorAnswerType::MultipleChoice { choices, .. } = &question.answer_type else {
        panic!("expected multiple choice");
    };
    choices.clone()
}

#[test]
fn stored_legacy_scope_and_mixed_questions_show_plain_labels_before_and_after_explanation() {
    for (legacy_confirm, legacy_reject, presented_confirm, mixed) in [
        (LEGACY_CHOICES[1].0, LEGACY_CHOICES[1].1, CONFIRM_SCOPE, false),
        (LEGACY_CHOICES[2].0, LEGACY_CHOICES[2].1, CONFIRM_MIXED, true),
    ] {
        let mut review = high_deferred_scope(true);
        if mixed {
            review.findings.push(
                boss_pr_review::ReviewFinding::builder()
                    .id("C2")
                    .sources(vec!["claude_reviewer".into()])
                    .severity(ReviewFindingSeverity::High)
                    .category(boss_pr_review::ReviewFindingCategory::Correctness)
                    .file("src/lib.rs")
                    .title("Missing null guard")
                    .detail("Add a guard.")
                    .confidence(boss_pr_review::ReviewFindingConfidence::High)
                    .build(),
            );
        }
        let (db, revision_id, execution_id, _) = fixture_for_review("legacy-present", &review);
        dispose(
            &db,
            &revision_id,
            &execution_id,
            "C1",
            FindingDisposition::ScopeDisposition,
        )
        .unwrap();
        if mixed {
            dispose(
                &db,
                &revision_id,
                &execution_id,
                "C2",
                FindingDisposition::RejectedPremise,
            )
            .unwrap();
        }
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision_id])
            .unwrap();
        drop(conn);
        db.reconcile_stale_attention_signals().unwrap();
        let question_id = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();
        let conn = db.connect().unwrap();
        let stored: String = conn
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = ?1",
                [&question_id],
                |row| row.get(0),
            )
            .unwrap();
        let mut stored_question: OperatorQuestion = serde_json::from_str(&stored).unwrap();
        stored_question.answer_type = OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(legacy_confirm),
            OperatorChoiceOption::resume(legacy_reject),
        ]);
        stored_question.explanation = format!(
            "Context:\nDecide.\n{legacy_confirm}: leave it.\n{legacy_reject}: fix it.\nRecommendation:\n{legacy_confirm}\nEvidence supports leaving it.\nDetails:\nstored."
        );
        conn.execute(
            "UPDATE operator_questions SET question_json = ?2, original_question_json = ?2 WHERE id = ?1",
            params![question_id, serde_json::to_string(&stored_question).unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO finding_decision_explanations(question_id, enqueued_at, finished) VALUES (?1, 1, 1)",
            [&question_id],
        )
        .unwrap();
        drop(conn);

        let before = &db.list_operator_questions(&revision_id).unwrap()[0].question;
        assert_eq!(
            presented_choices(before),
            vec![
                presented_confirm.to_string(),
                present_choice_label(legacy_reject).to_string()
            ],
            "{legacy_confirm}"
        );
        assert!(
            before
                .explanation
                .contains(&format!("Recommendation:\n{presented_confirm}\n")),
            "{}",
            before.explanation
        );
        assert!(!before.explanation.contains(legacy_confirm), "{}", before.explanation);
        let durable: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = ?1",
                [&question_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(durable.contains(legacy_confirm), "stored row stays legacy: {durable}");

        let mut generated = stored_question.clone();
        generated.explanation = format!(
            "What this question is asking:\nThe PR leaves a case out.\n\nWhat the finding wants:\nCover the case.\n\nWhat the scope increase would be:\nA small extra hunk.\n\nWhat happens if you drop it:\nThe case stays uncovered.\n\nRecommendation:\n{legacy_confirm}\nEvidence already covers it.\n\nDetails:\nstored."
        );
        let pending = db.prepare_finding_decisions().unwrap();
        assert!(
            pending.is_empty(),
            "finished explanation bookkeeping must not enqueue again"
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
                params![question_id, serde_json::to_string(&generated).unwrap()],
            )
            .unwrap();
        let after = &db.list_operator_questions(&revision_id).unwrap()[0].question;
        assert_eq!(
            presented_choices(after),
            vec![
                presented_confirm.to_string(),
                present_choice_label(legacy_reject).to_string()
            ]
        );
        assert!(
            after
                .explanation
                .contains(&format!("Recommendation:\n{presented_confirm}\n")),
            "{}",
            after.explanation
        );

        let WorkItem::Task(task) = db.get_work_item(&revision_id).unwrap() else {
            panic!("revision");
        };
        let board = task.operator_question.expect("board projection");
        assert_eq!(
            presented_choices(&board),
            vec![
                presented_confirm.to_string(),
                present_choice_label(legacy_reject).to_string()
            ]
        );

        db.answer_operator_question(
            &question_id,
            OperatorAnswer::MultipleChoice {
                value: presented_confirm.into(),
            },
        )
        .unwrap();
        let row = &db.list_finding_dispositions_for_work_item(&revision_id).unwrap()[0];
        assert_eq!(row.owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
    }
}

#[test]
fn refusal_shell_quotes_a_headline_with_backticks_and_quotes() {
    let mut review = high_deferred_scope(true);
    review.findings[0].title = r#"Fix `broken` "quote" handling"#.into();
    let (db, revision_id, execution_id, _) = fixture_for_review("quoted-headline", &review);
    dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::ScopeDisposition,
    )
    .unwrap();
    let refusal = run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
        .expect_err("owed confirmation must refuse");
    assert!(
        refusal.contains("--question 'Ship #42 without this work: Fix `broken` \"quote\" handling?'"),
        "{refusal}"
    );
    assert!(
        !refusal.contains(r#"--question "Ship"#),
        "headline must not sit in double quotes: {refusal}"
    );
}

fn mixed_per_item_fixture() -> (WorkDb, String, OperatorQuestion, boss_protocol::OperatorQuestionView) {
    let mut review = medium_findings(2);
    review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    review.findings[1].severity = ReviewFindingSeverity::High;
    let (db, task, execution, _) = fixture_for_review("mixed-per-item", &review);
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
    let OperatorAnswerType::PerItemChoice { items, .. } = &stored.answer_type else {
        panic!("expected per-item mixed card, got {:?}", stored.answer_type);
    };
    assert_eq!(items.len(), 2);
    (db, task, question, stored)
}

#[test]
fn mixed_scope_and_rejection_answers_independently_and_records_deferral() {
    let (db, task, _, stored) = mixed_per_item_fixture();
    db.answer_operator_question(
        &stored.id,
        OperatorAnswer::PerItemChoice {
            choices: BTreeMap::from([("f_1".into(), MIXED_ACCEPT.into()), ("f_2".into(), SCOPE_FIX.into())]),
        },
    )
    .unwrap();
    let rows = db.list_finding_dispositions_for_work_item(&task).unwrap();
    let scope = rows.iter().find(|r| r.finding_id == "f_1").unwrap();
    let rejection = rows.iter().find(|r| r.finding_id == "f_2").unwrap();
    assert_eq!(scope.owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
    assert_eq!(rejection.owner_answer.as_deref(), Some(ANSWER_OVERTURNED));
    let task_row = query_task(&db.connect().unwrap(), &task).unwrap().unwrap();
    assert_eq!(task_row.status, TaskStatus::Todo);
    let (_, required_section) = task_row
        .description
        .split_once("### Required to fix in this PR (in scope)")
        .expect("rejected-only continuation must list findings to fix");
    let (only_required, accepted_section) = required_section
        .split_once("### Accepted as deferred scope")
        .expect("accepted-deferred section missing");
    assert!(only_required.contains("f_2"), "{only_required}");
    assert!(!only_required.contains("f_1"), "{only_required}");
    assert!(accepted_section.contains("f_1"), "{accepted_section}");
    let deferred = followups(&db, &task);
    assert_eq!(deferred.len(), 1, "only the accepted scope finding is deferred");
    assert!(deferred[0].name.contains("f_1"));
    assert!(is_scheduled_followup(&deferred[0]));
}

#[test]
fn duplicate_scope_rows_coalesce_to_one_item_and_one_deferral() {
    let mut review = medium_findings(1);
    review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    let (db, task, execution, _) = fixture_for_review("dup-scope", &review);
    dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
    let payload = serde_json::to_string(&FindingDispositionProposalPayload {
        finding_id: "f_1".into(),
        disposition: FindingDisposition::ScopeDisposition,
        evidence: "`git log` shows mono#3780 landed the hunk at src/lib.rs:42 (second proposal).".into(),
    })
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: &execution,
        work_item_id: &task,
        kind: ProposalKind::FindingDisposition,
        payload_json: &payload,
        idempotency_key: "dispose-f_1-scope_disposition-again",
    })
    .unwrap()
    .unwrap();
    let rows = db.list_finding_dispositions_for_work_item(&task).unwrap();
    assert_eq!(rows.len(), 2, "two proposal keys must produce two rows");
    let conn = db.connect().unwrap();
    let (owed, titles) = owed_rejections(&conn, &task).unwrap();
    let subject = resolve_question_subject(&conn, &task).unwrap();
    let question = build_decision_question(&owed, &titles, subject);
    drop(conn);
    let OperatorAnswerType::PerItemChoice { items, .. } = &question.answer_type else {
        panic!("expected coalesced per-item card, got {:?}", question.answer_type);
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "f_1");
    assert!(
        items[0]
            .evidence
            .as_deref()
            .is_some_and(|e| e.contains("second proposal")),
        "latest evidence must win: {:?}",
        items[0].evidence
    );
    run_done(&db, &task, &execution, RunDoneOutcome::Blocked, Some(question.clone())).unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "needs owner", &question)
        .unwrap();
    let stored = &db.list_operator_questions(&task).unwrap()[0];
    db.answer_operator_question(
        &stored.question.id,
        OperatorAnswer::PerItemChoice {
            choices: BTreeMap::from([("f_1".into(), SCOPE_ACCEPT.into())]),
        },
    )
    .unwrap();
    let rows = db.list_finding_dispositions_for_work_item(&task).unwrap();
    assert!(
        rows.iter()
            .all(|row| row.owner_answer.as_deref() == Some(ANSWER_CONFIRMED))
    );
    assert_eq!(followups(&db, &task).len(), 1, "one finding must produce one follow-up");
}

#[test]
fn legacy_multiple_choice_scope_card_still_records_each_label() {
    for recovered in [false, true] {
        for choice in [LEGACY_CONFIRM_SCOPE, LEGACY_REJECT_SCOPE] {
            let mut review = medium_findings(1);
            review.findings[0].required_resolution = Some(ReviewFindingResolution::ScopeDisposition);
            review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
            let (db, task, execution, _) = fixture_for_review("legacy-mc", &review);
            dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
            let question = OperatorQuestion {
                text: "Decide whether to leave finding f_1 (medium) out of this PR?".into(),
                answer_type: OperatorAnswerType::multiple_choice(vec![
                    OperatorChoiceOption::resume(LEGACY_CONFIRM_SCOPE),
                    OperatorChoiceOption::resume(LEGACY_REJECT_SCOPE),
                ]),
                explanation: "Context:\nLegacy scope card.".into(),
            };
            let question_json = serde_json::to_string(&question).unwrap();
            let proposal_id = if recovered {
                RECOVERED_REVIEW_PROPOSAL
            } else {
                "legacy-scope-proposal"
            };
            let conn = db.connect().unwrap();
            if recovered {
                conn.execute(
                    "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                    [&execution],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
                 VALUES ('legacy-q', ?1, ?2, ?3, ?4, 'open', ?5)",
                params![task, execution, proposal_id, question_json, now_string()],
            )
            .unwrap();
            conn.execute(
                "UPDATE pr_review_finding_dispositions SET confirmation_question_id = 'legacy-q' WHERE work_item_id = ?1",
                [&task],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', autostart = 0 WHERE id = ?1",
                [&task],
            )
            .unwrap();
            drop(conn);
            db.answer_operator_question("legacy-q", OperatorAnswer::MultipleChoice { value: choice.into() })
                .unwrap();
            let row = &db.list_finding_dispositions_for_work_item(&task).unwrap()[0];
            assert_eq!(
                row.owner_answer.as_deref(),
                Some(if choice == LEGACY_CONFIRM_SCOPE {
                    ANSWER_CONFIRMED
                } else {
                    ANSWER_OVERTURNED
                })
            );
            let status = query_task(&db.connect().unwrap(), &task).unwrap().unwrap().status;
            let expected = if recovered && choice == LEGACY_CONFIRM_SCOPE {
                TaskStatus::InReview
            } else {
                TaskStatus::Todo
            };
            assert_eq!(status, expected, "recovered={recovered} choice={choice}");
        }
    }
}

#[test]
fn mixed_all_accept_distinguishes_deferred_scope_from_confirmed_rejections() {
    let (db, task, _, stored) = mixed_per_item_fixture();
    db.answer_operator_question(
        &stored.id,
        OperatorAnswer::PerItemChoice {
            choices: BTreeMap::from([("f_1".into(), MIXED_ACCEPT.into()), ("f_2".into(), MIXED_ACCEPT.into())]),
        },
    )
    .unwrap();
    let rows = db.list_finding_dispositions_for_work_item(&task).unwrap();
    let scope = rows.iter().find(|r| r.finding_id == "f_1").unwrap();
    let rejection = rows.iter().find(|r| r.finding_id == "f_2").unwrap();
    assert_eq!(scope.owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
    assert_eq!(rejection.owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
    let task_row = query_task(&db.connect().unwrap(), &task).unwrap().unwrap();
    assert_eq!(task_row.status, TaskStatus::Todo);
    assert!(
        task_row
            .description
            .contains("Accepted scope findings (f_1) were recorded as deferred scope")
    );
    assert!(
        task_row
            .description
            .contains("Accepted rejections are confirmed as wrongly raised; do not fix them.")
    );
    assert!(!task_row.description.contains("All listed scope dispositions"));
    assert!(!task_row.description.contains("### Required to fix"));
    let deferred = db
        .list_open_deferred_scope_attentions_for_product(&task_row.product_id)
        .unwrap();
    assert_eq!(deferred.len(), 1, "only the accepted scope finding is deferred");
    assert!(deferred[0].item.title.contains("f_1"));
}

#[test]
fn evidence_lookup_error_rolls_back_owner_answer() {
    let (db, task, mut question, stored) = mixed_per_item_fixture();
    let OperatorAnswerType::PerItemChoice { items, .. } = &mut question.answer_type else {
        unreachable!();
    };
    items[0].evidence = None;
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE operator_questions SET question_json = ?1 WHERE id = ?2",
        params![serde_json::to_string(&question).unwrap(), stored.id],
    )
    .unwrap();
    // A malformed SQLite value forces the fallback SELECT to fail decoding evidence.
    conn.execute(
        "UPDATE pr_review_finding_dispositions SET evidence = x'80' WHERE finding_id = 'f_1'",
        [],
    )
    .unwrap();
    drop(conn);
    let error = db
        .answer_operator_question(
            &stored.id,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("f_1".into(), MIXED_ACCEPT.into()), ("f_2".into(), MIXED_ACCEPT.into())]),
            },
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("Invalid column type"), "{error:#}");
    let conn = db.connect().unwrap();
    let confirmed: i64 = conn
        .query_row(
            "SELECT count(*) FROM pr_review_finding_dispositions WHERE owner_answer IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(confirmed, 0, "failed evidence lookup must roll back all answers");
    let status: String = conn
        .query_row(
            "SELECT status FROM operator_questions WHERE id = ?1",
            [&stored.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "open");
    let task_row = query_task(&conn, &task).unwrap().unwrap();
    drop(conn);
    assert!(
        db.list_open_deferred_scope_attentions_for_product(&task_row.product_id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn stored_legacy_confirmation_choices_remain_answerable() {
    for (confirm, reject) in LEGACY_CHOICES {
        let question = OperatorQuestion {
            text: String::new(),
            explanation: String::new(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume(confirm),
                OperatorChoiceOption::resume(reject),
            ]),
        };
        assert!(is_confirmation_decision(&question));
        assert!(is_confirm_answer(confirm));
        assert!(!is_confirm_answer(reject));
    }
}

#[test]
fn every_confirmation_kind_names_the_work_in_plain_words() {
    let titles = parse_revision_findings("### [high] Require fresh CI before automatic merges\n**Finding id:** `C1`\n**File:** `merge.rs`\n\nRequire fresh results.").into_iter().map(|f| (f.id.clone(), f)).collect();
    for kinds in [
        vec!["scope_disposition"],
        vec!["rejected_premise"],
        vec!["not_reproducible"],
        vec!["already_handled"],
        vec!["scope_disposition", "rejected_premise"],
    ] {
        let owed = kinds
            .into_iter()
            .map(|kind| OwedRejection {
                finding_id: "C1".into(),
                severity: "high".into(),
                disposition: kind.into(),
                evidence: "Existing checks cover this.".into(),
                review_round: 1,
            })
            .collect::<Vec<_>>();
        let question = build_decision_question(&owed, &titles, None);
        let (work, choices) = match question.answer_type {
            OperatorAnswerType::MultipleChoice { choices, .. } => (question.text, choices),
            OperatorAnswerType::PerItemChoice { items, choices, .. } => (items[0].label.clone(), choices),
            other => panic!("unexpected decision: {other:?}"),
        };
        assert!(work.contains("Require fresh CI before automatic merges"));
        for text in std::iter::once(work).chain(choices) {
            for jargon in ["disposition", "finding id", "rejected_premise", "leaf", "C1"] {
                assert!(!text.contains(jargon), "{text}");
            }
        }
    }
}

fn scope_review_for_pr(pr_url: &str) -> boss_pr_review::ReviewResult {
    boss_pr_review::ReviewResult {
        pr_url: pr_url.into(),
        head_sha: "cafebabe".into(),
        summary: "Remaining content groups need tracking.".into(),
        revision_warranted: true,
        findings: vec![
            boss_pr_review::ReviewFinding::builder()
                .id("C1")
                .sources(vec!["claude_reviewer".into()])
                .severity(ReviewFindingSeverity::High)
                .category(boss_pr_review::ReviewFindingCategory::DeferredScope)
                .file("packages/contracts/src/math-middle-example.ts")
                .title("Record a follow-up for remaining geometry, data, and probability groups")
                .detail("Track the remaining 159 procedures in a durable follow-up.")
                .confidence(boss_pr_review::ReviewFindingConfidence::High)
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("Cite mono#3780 and src/lib.rs:42.")
                .build(),
        ],
        regression_check: boss_pr_review::RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    }
}

fn worker_claimed_scope_question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Accept leaving finding C1 (high) out of this PR?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(LEGACY_CONFIRM_SCOPE),
            OperatorChoiceOption::resume(LEGACY_REJECT_SCOPE),
        ]),
        explanation: "Context:\n\
                      A deferred-scope record has been filed to track all three remaining groups.\n\
                      Recommendation:\n\
                      Confirm because the remaining work is now explicitly tracked by a deferred-scope proposal."
            .into(),
    }
}

#[test]
fn disposition_question_with_recorded_deferral_links_gated_autostart_followup_and_unblocks_on_merge() {
    let pr_url = "https://github.com/org/repo/pull/274";
    let review = scope_review_for_pr(pr_url);
    let (db, revision_id, execution_id, _) = fixture_for_review("recorded-deferral-confirm", &review);

    let revision_task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
    let parent_id = revision_task.parent_task_id.clone().expect("revision has parent");
    let product_id = revision_task.product_id.clone();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            params![&parent_id, pr_url],
        )
        .unwrap();
    }

    // Revision worker files a real `deferred_scope` proposal: immediately creates
    // an engine-owned follow-up work item (autostart on, gated on parent merging).
    let deferral_payload = serde_json::to_string(&boss_protocol::DeferredScopeProposalPayload {
        finding: None,
        summary: "Remaining 159 geometry, data, and probability procedures".into(),
        reason: "Keep PR focused on algebra and functions".into(),
    })
    .unwrap();
    let submitted = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &revision_id,
            kind: boss_protocol::ProposalKind::DeferredScope,
            payload_json: &deferral_payload,
            idempotency_key: "defer-remaining-groups",
        })
        .unwrap()
        .expect("deferred_scope proposal must apply");
    let followup_id = submitted
        .proposal
        .applied_ref
        .expect("deferred_scope proposal produces a follow-up work item id");

    let followup = query_task(&db.connect().unwrap(), &followup_id).unwrap().unwrap();
    assert!(followup.autostart, "follow-up must have autostart enabled");
    assert!(!followup.deferred, "follow-up must not be parked as deferred");
    assert_eq!(followup.status, TaskStatus::Blocked);
    assert_eq!(followup.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(followup.kind, TaskKind::Followup);
    assert_eq!(followup.origin_pr_number, Some(274));
    assert_eq!(
        followup.name,
        "Deferred: Remaining 159 geometry, data, and probability procedures"
    );
    assert!(
        followup
            .description
            .contains("Keep PR focused on algebra and functions")
    );
    assert!(followup.description.contains(pr_url));

    // Linked bidirectionally on both items' dependency details.
    let parent_deps = db
        .list_dependencies_detailed(boss_protocol::ListDependenciesInput {
            work_item: parent_id.clone(),
            direction: None,
        })
        .unwrap();
    assert!(
        parent_deps
            .dependents
            .iter()
            .any(|e| e.id == followup_id && e.relation == crate::work_dependencies::RELATION_BLOCKS)
    );
    let followup_deps = db
        .list_dependencies_detailed(boss_protocol::ListDependenciesInput {
            work_item: followup_id.clone(),
            direction: None,
        })
        .unwrap();
    assert!(
        followup_deps
            .prerequisites
            .iter()
            .any(|e| e.id == parent_id && e.relation == crate::work_dependencies::RELATION_BLOCKS)
    );

    // Worker disposes C1 as `scope_disposition` and raises the confirmation question.
    dispose_citing(&db, &revision_id, &execution_id, "C1", &followup_id);
    let question = worker_claimed_scope_question();
    run_done(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(question.clone()),
    )
    .unwrap();
    restore_legacy_scope_question(&db, &execution_id, &question);
    db.record_worker_awaiting_operator_answer(&execution_id, "awaiting scope confirmation", &question)
        .unwrap();

    // Decision card links the engine-created follow-up work item and states what Confirm gives up.
    let stored = &db.list_operator_questions(&revision_id).unwrap()[0].question;
    let deferral = stored
        .answer_type
        .scope_deferral()
        .expect("scope decision must carry resolved scope_deferral");
    assert_eq!(deferral.records.len(), 1);
    assert_eq!(deferral.records[0].id, followup_id);
    assert_eq!(deferral.records[0].work_item_id, followup_id);
    assert!(deferral.gives_up.contains("Confirm leaves out of this PR: C1 (high)"));
    assert!(
        deferral.confirm_effect.contains("gated on PR merge, autostart on")
            && deferral.confirm_effect.contains("Confirm leaves it scheduled"),
        "unexpected confirm_effect: {}",
        deferral.confirm_effect
    );
    assert!(
        deferral
            .reject_effect
            .as_deref()
            .is_some_and(|r| r.contains("Reject archives")),
        "unexpected reject_effect: {:?}",
        deferral.reject_effect
    );

    // Confirm leaves the gated follow-up as-is without creating duplicates.
    let chores_before = db.get_work_tree(&product_id).unwrap().chores.len();
    db.answer_operator_question(
        &stored.id,
        OperatorAnswer::MultipleChoice {
            value: LEGACY_CONFIRM_SCOPE.into(),
        },
    )
    .unwrap();
    let chores_after = db.get_work_tree(&product_id).unwrap().chores.len();
    assert_eq!(chores_before, chores_after);

    let still_gated = query_task(&db.connect().unwrap(), &followup_id).unwrap().unwrap();
    assert_eq!(still_gated.status, TaskStatus::Blocked);
    assert!(still_gated.autostart);

    // Once the originating PR merges (`done`), the follow-up unblocks to `todo` automatically.
    db.update_work_item(
        &parent_id,
        boss_protocol::WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let unblocked = query_task(&db.connect().unwrap(), &followup_id).unwrap().unwrap();
    assert_eq!(unblocked.status, TaskStatus::Todo);
    assert!(unblocked.autostart);
}

#[test]
fn disposition_question_with_only_claimed_deferral_shows_no_followup_filed_and_cannot_be_satisfied_by_prose() {
    let pr_url = "https://github.com/org/repo/pull/274";
    let review = scope_review_for_pr(pr_url);
    let (db, revision_id, execution_id, _) = fixture_for_review("claimed-only-deferral", &review);

    let revision_task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
    let parent_id = revision_task.parent_task_id.clone().unwrap();
    let product_id = revision_task.product_id.clone();

    // Create an unrelated task in the same product and cite it in prose + PR body:
    // prose citations must NEVER satisfy deferred-scope tracking.
    let unrelated = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(&product_id)
                .name("Unrelated chore")
                .description("Unrelated work")
                .build(),
        )
        .unwrap();
    db.set_execution_pr_body_before(
        &execution_id,
        &format!(
            "## Summary\nDeferred remaining scope; tracked separately in {} (T{}).",
            unrelated.id,
            unrelated.short_id.unwrap()
        ),
    )
    .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET description = description || '\n\n## Scope remaining\nGeometry and probability are deferred.' WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();
    }

    dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::ScopeDisposition,
    )
    .unwrap();
    drop_scope_followups(&db);
    let mut question = worker_claimed_scope_question();
    question
        .explanation
        .push_str(&format!("\nTracked in {}.", unrelated.id));
    run_done(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(question.clone()),
    )
    .unwrap();
    restore_legacy_scope_question(&db, &execution_id, &question);
    db.record_worker_awaiting_operator_answer(&execution_id, "awaiting scope confirmation", &question)
        .unwrap();

    let stored = &db.list_operator_questions(&revision_id).unwrap()[0].question;
    let deferral = stored
        .answer_type
        .scope_deferral()
        .expect("scope decision must carry scope_deferral");
    assert!(
        deferral.records.is_empty(),
        "worker prose citations must not satisfy deferred-scope tracking: {:?}",
        deferral.records
    );
    assert!(deferral.claimed_tracking);
    assert_eq!(
        deferral.confirm_effect,
        "Confirm drops this work; nothing will be filed."
    );
    assert!(deferral.gives_up.contains("Confirm leaves out of this PR: C1 (high)"));
    assert!(
        !stored
            .explanation
            .contains("A deferred-scope record has been filed to track all three remaining groups")
            && !stored
                .explanation
                .contains("now explicitly tracked by a deferred-scope proposal"),
        "card must not repeat the worker's unverified claim: {}",
        stored.explanation
    );
    assert!(
        stored
            .explanation
            .to_ascii_lowercase()
            .contains("no follow-up is filed"),
        "explanation must state plainly that no follow-up is filed: {}",
        stored.explanation
    );

    let chores_before = db.get_work_tree(&product_id).unwrap().chores.len();
    db.answer_operator_question(
        &stored.id,
        OperatorAnswer::MultipleChoice {
            value: LEGACY_CONFIRM_SCOPE.into(),
        },
    )
    .unwrap();
    let chores_after = db.get_work_tree(&product_id).unwrap().chores.len();
    assert_eq!(
        chores_before, chores_after,
        "Confirm must not silently invent a follow-up when none was recorded"
    );
}

#[test]
fn staged_followup_task_proposal_is_not_valid_deferred_scope_tracking() {
    let pr_url = "https://github.com/org/repo/pull/274";
    let review = scope_review_for_pr(pr_url);
    let (db, revision_id, execution_id, _) = fixture_for_review("staged-followup-invalid", &review);

    let followup_payload = serde_json::to_string(&boss_protocol::FollowupTaskProposalPayload {
        proposed_name: "Add Middle MA geometry and probability worked examples".into(),
        proposed_description: "Cover the remaining 159 Middle MA procedures.".into(),
        proposed_effort: None,
        proposed_work_kind: None,
        rationale: "Split from PR #274.".into(),
    })
    .unwrap();
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &revision_id,
        kind: boss_protocol::ProposalKind::FollowupTask,
        payload_json: &followup_payload,
        idempotency_key: "stage-followup",
    })
    .unwrap()
    .unwrap()
    .staged_followup
    .expect("followup_task stages an attention member");

    dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::ScopeDisposition,
    )
    .unwrap();
    drop_scope_followups(&db);
    let question = worker_claimed_scope_question();
    run_done(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(question.clone()),
    )
    .unwrap();
    restore_legacy_scope_question(&db, &execution_id, &question);
    db.record_worker_awaiting_operator_answer(&execution_id, "awaiting scope confirmation", &question)
        .unwrap();

    let stored = &db.list_operator_questions(&revision_id).unwrap()[0].question;
    let deferral = stored.answer_type.scope_deferral().unwrap();
    assert!(
        deferral.records.is_empty(),
        "batch-waiting followup-task proposals must not count as filed follow-ups"
    );
    assert!(deferral.claimed_tracking);
    assert_eq!(
        deferral.confirm_effect,
        "Confirm drops this work; nothing will be filed."
    );
    assert!(
        stored.explanation.contains("waits for batch acceptance"),
        "explanation must call out that followup-task proposals do not track deferred scope: {}",
        stored.explanation
    );
}

#[test]
fn rejecting_scope_disposition_archives_followup_with_reason_and_resumes_revision() {
    let pr_url = "https://github.com/org/repo/pull/274";
    let review = scope_review_for_pr(pr_url);
    let (db, revision_id, execution_id, _) = fixture_for_review("reject-scope-archives", &review);

    let deferral_payload = serde_json::to_string(&boss_protocol::DeferredScopeProposalPayload {
        finding: None,
        summary: "Remaining geometry, data, and probability groups".into(),
        reason: "Split review".into(),
    })
    .unwrap();
    let followup_id = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &revision_id,
            kind: boss_protocol::ProposalKind::DeferredScope,
            payload_json: &deferral_payload,
            idempotency_key: "defer-reject",
        })
        .unwrap()
        .unwrap()
        .proposal
        .applied_ref
        .unwrap();

    dispose_citing(&db, &revision_id, &execution_id, "C1", &followup_id);
    assert_eq!(followups(&db, &revision_id).len(), 1, "the cited follow-up is reused");
    let question = worker_claimed_scope_question();
    run_done(
        &db,
        &revision_id,
        &execution_id,
        RunDoneOutcome::Blocked,
        Some(question.clone()),
    )
    .unwrap();
    restore_legacy_scope_question(&db, &execution_id, &question);
    db.record_worker_awaiting_operator_answer(&execution_id, "awaiting scope confirmation", &question)
        .unwrap();

    let qid = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();
    db.answer_operator_question(
        &qid,
        OperatorAnswer::MultipleChoice {
            value: LEGACY_REJECT_SCOPE.into(),
        },
    )
    .unwrap();

    let (boss_protocol::WorkItem::Chore(archived) | boss_protocol::WorkItem::Task(archived)) =
        db.get_work_item(&followup_id).unwrap()
    else {
        panic!("expected follow-up work item");
    };
    assert_eq!(archived.status, TaskStatus::Archived);
    assert!(
        archived
            .archived_reason
            .as_deref()
            .is_some_and(|r| r.contains("Scope disposition rejected") && r.contains("fixed in the originating PR")),
        "archived_reason must record why the follow-up was archived: {:?}",
        archived.archived_reason
    );

    let rev = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
    assert_eq!(rev.status, TaskStatus::Todo, "Reject must resume the revision");
    assert!(rev.description.contains("Archived deferred-scope follow-up(s):"));
}

#[test]
fn scope_disposition_routes_to_gatekeeper_and_flags_required_by_original_brief() {
    assert_scope_gatekeeper_requires_human_without_followup(true);
}

#[test]
fn scope_disposition_without_brief_requirement_still_requires_human_when_untracked() {
    assert_scope_gatekeeper_requires_human_without_followup(false);
}

fn assert_scope_gatekeeper_requires_human_without_followup(brief_required: bool) {
    let pr_url = "https://github.com/org/repo/pull/88";
    let review = boss_pr_review::ReviewResult {
        pr_url: pr_url.into(),
        head_sha: "cafebabe".into(),
        summary: "Missing stall timeout.".into(),
        revision_warranted: true,
        findings: vec![
            boss_pr_review::ReviewFinding::builder()
                .id("C1")
                .sources(vec!["claude_reviewer".into()])
                .severity(ReviewFindingSeverity::High)
                .category(boss_pr_review::ReviewFindingCategory::DeferredScope)
                .file("src/upload.rs")
                .title("Skip byte-level stall timeout on release stream")
                .detail("Upload stream lacks the byte-level stall timeout.")
                .confidence(boss_pr_review::ReviewFindingConfidence::High)
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("Cite mono#3780 and src/lib.rs:42.")
                .build(),
        ],
        regression_check: boss_pr_review::RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    };
    let (db, revision_id, execution_id, _) = fixture_for_review("gatekeeper-brief-required", &review);
    let rev_before = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
    let parent_id = rev_before.parent_task_id.clone().unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET description = ?2 WHERE id = ?1",
            params![
                &parent_id,
                if brief_required {
                    "Implement release upload with a byte-level stall timeout so hung transfers abort."
                } else {
                    "General upload improvements."
                }
            ],
        )
        .unwrap();
    }

    dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::ScopeDisposition,
    )
    .unwrap();
    drop_scope_followups(&db);

    let question = OperatorQuestion {
        text: "Accept leaving finding C1 (high) out of this PR?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(LEGACY_CONFIRM_SCOPE),
            OperatorChoiceOption::resume(LEGACY_REJECT_SCOPE),
        ]),
        explanation: "Context:\nPropose skipping stall timeout.\nRecommendation:\nConfirm.".into(),
    };
    let done_payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Asking to skip stall timeout.".into(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    legacy_scope_gatekeeper_ingress(&db, &execution_id, &question, &done_payload);

    let resolved_q = db.execution_operator_question(&execution_id).unwrap().unwrap();
    let deferral = resolved_q.answer_type.scope_deferral().unwrap();
    assert_eq!(deferral.required_by_original_brief, brief_required);
    assert_eq!(
        resolved_q.explanation.contains("The original brief required this."),
        brief_required
    );
    assert_eq!(
        deferral.confirm_effect,
        "Confirm drops this work; nothing will be filed."
    );

    db.record_worker_awaiting_operator_answer(&execution_id, "awaiting gatekeeper", &resolved_q)
        .unwrap();
    let parked_rev = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
    assert_eq!(parked_rev.status, TaskStatus::Blocked);
    assert_eq!(
        parked_rev.blocked_reason.as_deref(),
        Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER),
        "scope-disposition question must route to gatekeeper rather than human Needs Attention"
    );
    let listed_questions = db.list_operator_questions(&revision_id).unwrap();
    assert_eq!(listed_questions.len(), 1);
    assert_eq!(
        listed_questions[0].status,
        boss_protocol::OperatorQuestionStatus::PendingGatekeeper,
        "question stays pending_gatekeeper while background coordinator evaluates"
    );

    let gk_event = db
        .get_active_gatekeeper_event_for_item(&revision_id)
        .unwrap()
        .expect("active gatekeeper event must exist");
    db.mark_gatekeeper_event_evaluating(&gk_event.id, Some("spawn-tok-scope"))
        .unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: gk_event.id.clone(),
        spawn_token: "spawn-tok-scope".into(),
    };

    // Gatekeeper cannot autonomously Confirm dropping work required by the original brief with no follow-up.
    let refused = db
        .resolve_gatekeeper_event(
            &binding,
            "Try confirming dropped brief work",
            boss_protocol::GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::MultipleChoice {
                    value: LEGACY_CONFIRM_SCOPE.into(),
                }),
            },
        )
        .expect_err("dropping brief-required work with no follow-up must require human escalation");
    let gk_err = refused
        .downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
        .expect("must be GatekeeperError");
    assert_eq!(gk_err.reason, boss_protocol::GatekeeperRefusal::HumanOnly);

    // Gatekeeper CAN autonomously Reject so the revision implements the required deliverable, recording its reasoning.
    let detail = db
        .resolve_gatekeeper_event(
            &binding,
            "Original brief explicitly required byte-level stall timeout; fix in this PR.",
            boss_protocol::GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::MultipleChoice {
                    value: LEGACY_REJECT_SCOPE.into(),
                }),
            },
        )
        .unwrap();
    assert_eq!(
        detail.event.disposition,
        Some(boss_protocol::GatekeeperDisposition::Answered)
    );
    assert_eq!(
        detail.event.decision_summary.as_deref(),
        Some("Original brief explicitly required byte-level stall timeout; fix in this PR.")
    );
    let disp_row = &db.list_finding_dispositions_for_work_item(&revision_id).unwrap()[0];
    assert_eq!(disp_row.owner_answer.as_deref(), Some(ANSWER_OVERTURNED));
    let resumed_rev = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
    assert_eq!(resumed_rev.status, TaskStatus::Todo);
}

#[test]
fn negated_disclosure_is_not_treated_as_tracking_claim_and_gatekeeper_forward_rejects_unverified_claim() {
    assert!(!claims_deferral_tracked(
        "No follow-up is filed; Confirm drops this work and nothing will be filed."
    ));
    assert!(!claims_deferral_tracked(
        "Leaving finding C1 out of this PR without a follow-up task. Untracked remainder."
    ));
    assert!(claims_deferral_tracked(
        "A deferred-scope record has been filed to track the remaining groups."
    ));

    let pr_url = "https://github.com/org/repo/pull/89";
    let review = boss_pr_review::ReviewResult {
        pr_url: pr_url.into(),
        head_sha: "cafebabe".into(),
        summary: "Missing stall timeout.".into(),
        revision_warranted: true,
        findings: vec![
            boss_pr_review::ReviewFinding::builder()
                .id("C1")
                .sources(vec!["claude_reviewer".into()])
                .severity(ReviewFindingSeverity::High)
                .category(boss_pr_review::ReviewFindingCategory::DeferredScope)
                .file("src/upload.rs")
                .title("Skip byte-level stall timeout on release stream")
                .detail("Upload stream lacks the byte-level stall timeout.")
                .confidence(boss_pr_review::ReviewFindingConfidence::High)
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("Cite mono#3780 and src/lib.rs:42.")
                .build(),
        ],
        regression_check: boss_pr_review::RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    };
    let (db, revision_id, execution_id, _) = fixture_for_review("gatekeeper-forward-scope", &review);
    let parent_id = query_task(&db.connect().unwrap(), &revision_id)
        .unwrap()
        .unwrap()
        .parent_task_id
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET description = 'Implement release upload with a byte-level stall timeout.' WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();

    dispose(
        &db,
        &revision_id,
        &execution_id,
        "C1",
        FindingDisposition::ScopeDisposition,
    )
    .unwrap();
    drop_scope_followups(&db);

    let honest_question = OperatorQuestion {
        text: "Accept leaving finding C1 (high) out of this PR?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(LEGACY_CONFIRM_SCOPE),
            OperatorChoiceOption::resume(LEGACY_REJECT_SCOPE),
        ]),
        explanation: "Context:\nNo follow-up is filed; Confirm drops this work.\nRecommendation:\nReject.".into(),
    };
    let done_payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Asking whether to drop stall timeout.".into(),
        question: Some(honest_question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    legacy_scope_gatekeeper_ingress(&db, &execution_id, &honest_question, &done_payload);

    let resolved_q = db.execution_operator_question(&execution_id).unwrap().unwrap();
    assert!(
        !resolved_q.answer_type.scope_deferral().unwrap().claimed_tracking,
        "honest 'No follow-up is filed' disclosure must not set claimed_tracking"
    );
    db.record_worker_awaiting_operator_answer(&execution_id, "awaiting gatekeeper", &resolved_q)
        .unwrap();

    let gk_event = db.get_active_gatekeeper_event_for_item(&revision_id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&gk_event.id, Some("spawn-tok-fwd"))
        .unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: gk_event.id,
        spawn_token: "spawn-tok-fwd".into(),
    };

    let bad_forward = format!(
        "Context:\nA follow-up task has been filed separately for the stall timeout.\n\
         {LEGACY_CONFIRM_SCOPE}:\nDrops it from this PR.\n\
         {LEGACY_REJECT_SCOPE}:\nImplements it in this PR.\n\
         Recommendation:\nReject."
    );
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "Forward false claim",
            boss_protocol::GatekeeperResolution::Forward {
                text: "Accept leaving finding C1 (high) out of this PR?".into(),
                explanation: bad_forward,
            },
        )
        .expect_err("forwarding an unverified deferral claim with no follow-up must be refused");
    assert!(err.to_string().contains("no follow-up is filed"), "{err}");

    let clean_forward = format!(
        "Context:\nNo follow-up is filed for the byte-level stall timeout.\n\
         {LEGACY_CONFIRM_SCOPE}:\nConfirm drops this work; nothing will be filed.\n\
         {LEGACY_REJECT_SCOPE}:\nResumes the revision to implement the stall timeout in this PR.\n\
         Recommendation:\nReject so the required timeout lands in this PR."
    );
    db.resolve_gatekeeper_event(
        &binding,
        "Escalate brief-required drop decision to human",
        boss_protocol::GatekeeperResolution::Forward {
            text: "Accept leaving finding C1 (high) out of this PR?".into(),
            explanation: clean_forward,
        },
    )
    .unwrap();

    let forwarded = &db.list_operator_questions(&revision_id).unwrap()[0];
    assert_eq!(forwarded.status, boss_protocol::OperatorQuestionStatus::Open);
    assert!(
        forwarded
            .question
            .explanation
            .contains("The original brief required this."),
        "forwarded explanation must retain original-brief requirement notice: {}",
        forwarded.question.explanation
    );
    assert_eq!(
        forwarded.question.answer_type.scope_deferral().unwrap().confirm_effect,
        "Confirm drops this work; nothing will be filed."
    );
}

/// A follow-up whose marker names the finding it covers.
fn file_finding_record(db: &WorkDb, execution: &str, provenance: &str, finding_id: &str) -> Task {
    crate::deferred_scope::create_followup_in_tx(
        &db.connect().unwrap(),
        None,
        execution,
        provenance,
        &crate::deferred_scope::finding_marker_line("remaining groups", "Split review", finding_id),
    )
    .unwrap()
}

fn file_scope_record(db: &WorkDb, execution: &str, provenance: &str) -> Task {
    crate::deferred_scope::create_followup_in_tx(
        &db.connect().unwrap(),
        None,
        execution,
        provenance,
        "[deferred-scope] summary=\"Remaining geometry, data, and probability groups\" reason=\"Split review\"",
    )
    .unwrap()
}

#[test]
fn per_finding_cards_refresh_tracking_and_archive_only_rejected_records() {
    let mut review = scope_review_for_pr("https://github.com/org/repo/pull/274");
    let mut second = review.findings[0].clone();
    second.id = Some("C2".into());
    second.title = "Document independent parser compatibility rules".into();
    review.findings.push(second);
    let (db, revision, execution, _) = fixture_for_review("per-finding-records", &review);
    for id in ["C1", "C2"] {
        dispose(&db, &revision, &execution, id, FindingDisposition::ScopeDisposition).unwrap();
    }
    let question = worker_claimed_scope_question();
    run_done(
        &db,
        &revision,
        &execution,
        RunDoneOutcome::Blocked,
        Some(question.clone()),
    )
    .unwrap();
    db.record_worker_awaiting_operator_answer(&execution, "scope decision", &question)
        .unwrap();
    let read = || db.list_operator_questions(&revision).unwrap().remove(0);
    let initial = read();
    let OperatorAnswerType::PerItemChoice { items, .. } = &initial.question.answer_type else {
        panic!("new scope cards must keep per-finding choices");
    };
    let filed: Vec<String> = items
        .iter()
        .map(|item| item.scope_deferral.as_ref().unwrap().records[0].id.clone())
        .collect();
    let (first, second) = (filed[0].clone(), filed[1].clone());
    assert_ne!(first, second, "each finding gets its own follow-up");
    let late = file_finding_record(&db, &execution, "late", "C1");
    let refreshed = read();
    let OperatorAnswerType::PerItemChoice { items, .. } = &refreshed.question.answer_type else {
        unreachable!()
    };
    let records = &items[0].scope_deferral.as_ref().unwrap().records;
    assert!(records.iter().any(|record| record.id == late.id), "{records:?}");
    assert_eq!(items[1].scope_deferral.as_ref().unwrap().records.len(), 1);
    let product = query_task(&db.connect().unwrap(), &revision)
        .unwrap()
        .unwrap()
        .product_id;
    let patch = db
        .get_work_runtime_patch(&product, std::slice::from_ref(&revision))
        .unwrap();
    let projected = patch
        .items
        .iter()
        .find_map(|entry| match &entry.item {
            WorkItem::Task(task) | WorkItem::Chore(task) if task.id == revision => Some(task),
            _ => None,
        })
        .unwrap();
    let OperatorAnswerType::PerItemChoice { items, .. } = &projected.operator_question.as_ref().unwrap().answer_type
    else {
        unreachable!()
    };
    assert_eq!(items[0].scope_deferral.as_ref().unwrap().records[0].id, first);
    db.answer_operator_question(
        &initial.question.id,
        OperatorAnswer::PerItemChoice {
            choices: BTreeMap::from([("C1".into(), SCOPE_FIX.into()), ("C2".into(), SCOPE_ACCEPT.into())]),
        },
    )
    .unwrap();
    assert_eq!(
        query_task(&db.connect().unwrap(), &first).unwrap().unwrap().status,
        TaskStatus::Archived
    );
    assert_ne!(
        query_task(&db.connect().unwrap(), &second).unwrap().unwrap().status,
        TaskStatus::Archived
    );
}

#[test]
fn scope_card_refreshes_late_records_and_does_not_archive_earlier_deferrals() {
    let review = scope_review_for_pr("https://github.com/org/repo/pull/274");
    let (db, revision, execution, _) = fixture_for_review("scope-record-isolation", &review);
    let earlier = file_scope_record(&db, &execution, "earlier");
    // A deferral that names no finding is never borrowed, however similar its wording.
    let current = resume_execution(&db, &revision);
    dispose(&db, &revision, &current, "C1", FindingDisposition::ScopeDisposition).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'archived' WHERE created_via LIKE 'deferred-scope:%' AND id != ?1",
            [&earlier.id],
        )
        .unwrap();
    let question = worker_claimed_scope_question();
    run_done(
        &db,
        &revision,
        &current,
        RunDoneOutcome::Blocked,
        Some(question.clone()),
    )
    .unwrap();
    restore_legacy_scope_question(&db, &current, &question);
    db.record_worker_awaiting_operator_answer(&current, "awaiting scope confirmation", &question)
        .unwrap();
    let read = || db.list_operator_questions(&revision).unwrap().remove(0);
    assert!(read().question.answer_type.scope_deferral().unwrap().records.is_empty());
    assert!(read().question.explanation.contains("No follow-up is filed"));
    let late = file_finding_record(&db, &current, "late", "C1");
    assert_eq!(
        read().question.answer_type.scope_deferral().unwrap().records[0].id,
        late.id
    );
    let (boss_protocol::WorkItem::Task(projected) | boss_protocol::WorkItem::Chore(projected)) =
        db.get_work_item(&revision).unwrap()
    else {
        panic!("task expected")
    };
    assert_eq!(
        projected
            .operator_question
            .unwrap()
            .answer_type
            .scope_deferral()
            .unwrap()
            .records[0]
            .id,
        late.id
    );
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&late.id])
        .unwrap();
    drop(conn);
    assert!(read().question.answer_type.scope_deferral().unwrap().records.is_empty());
    // Simulate a pre-upgrade card with no verified metadata.
    let qid = read().question.id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET question_json = ?2 WHERE id = ?1",
            params![qid, serde_json::to_string(&question).unwrap()],
        )
        .unwrap();
    assert!(read().question.answer_type.scope_deferral().is_some());
    db.answer_operator_question(
        &read().question.id,
        OperatorAnswer::MultipleChoice {
            value: LEGACY_REJECT_SCOPE.into(),
        },
    )
    .unwrap();
    assert_ne!(
        query_task(&db.connect().unwrap(), &earlier.id).unwrap().unwrap().status,
        TaskStatus::Archived
    );
}

#[test]
fn legacy_and_actioned_attention_tasks_never_get_engine_lifecycle_promises() {
    for choice in [LEGACY_CONFIRM_SCOPE, LEGACY_REJECT_SCOPE] {
        let review = scope_review_for_pr("https://github.com/org/repo/pull/274");
        let (db, revision, execution, _) = fixture_for_review("legacy-attention-lifecycle", &review);
        let legacy = file_scope_record(&db, &execution, "legacy");
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET created_via = 'attention', autostart = 0 WHERE id = ?1",
            [&legacy.id],
        )
        .unwrap();
        drop(conn);
        let other = crate::test_support::create_test_product_named(&db, "Other follow-up product");
        let (attention, _) = db
            .create_attention(
                boss_protocol::CreateAttentionInput::builder()
                    .kind("followup")
                    .association_task_id(&revision)
                    .source_kind("task_transcript")
                    .source_task_id(&revision)
                    .proposed_name("Remaining geometry, data, and probability groups")
                    .proposed_description("Remaining procedures")
                    .build(),
            )
            .unwrap();
        let group = db.answer_attention(&attention.id, None, false, false).unwrap();
        let mut overrides = HashMap::new();
        overrides.insert(
            attention.id,
            boss_protocol::FollowupMemberOverride {
                product_id: Some(other.id),
                ..Default::default()
            },
        );
        let actioned = db
            .action_attention_group(
                &group.id,
                false,
                &overrides,
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        let actioned_id = &actioned.produced_work_item_ids[0];
        assert!(
            !query_task(&db.connect().unwrap(), actioned_id)
                .unwrap()
                .unwrap()
                .autostart
        );
        dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();
        drop_scope_followups(&db);
        let question = worker_claimed_scope_question();
        run_done(
            &db,
            &revision,
            &execution,
            RunDoneOutcome::Blocked,
            Some(question.clone()),
        )
        .unwrap();
        restore_legacy_scope_question(&db, &execution, &question);
        db.record_worker_awaiting_operator_answer(&execution, "awaiting scope confirmation", &question)
            .unwrap();
        let record = db.list_operator_questions(&revision).unwrap().remove(0);
        assert!(record.question.answer_type.scope_deferral().unwrap().records.is_empty());
        assert!(!record.question.explanation.contains("leaves it scheduled"));
        db.answer_operator_question(
            &record.question.id,
            OperatorAnswer::MultipleChoice { value: choice.into() },
        )
        .unwrap();
        let unchanged = query_task(&db.connect().unwrap(), &legacy.id).unwrap().unwrap();
        assert!(!unchanged.autostart);
        assert_ne!(unchanged.status, TaskStatus::Archived);
        let actioned_task = query_task(&db.connect().unwrap(), actioned_id).unwrap().unwrap();
        assert!(!actioned_task.autostart);
        assert_ne!(actioned_task.status, TaskStatus::Archived);
    }
}

#[test]
fn archived_origin_followup_does_not_autostart() {
    let review = scope_review_for_pr("https://github.com/org/repo/pull/274");
    let (db, revision, execution, _) = fixture_for_review("archived-origin-deferral", &review);
    let conn = db.connect().unwrap();
    let root = crate::chain_helpers::chain_root(&conn, &revision).unwrap();
    conn.execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [root])
        .unwrap();
    drop(conn);
    let followup = file_scope_record(&db, &execution, "archived");
    assert!(!followup.autostart);
}

#[test]
fn scattered_generic_words_do_not_make_a_finding_brief_required() {
    let review = scope_review_for_pr("https://github.com/org/repo/pull/274");
    let (db, revision, _, _) = fixture_for_review("generic-brief-words", &review);
    let mut finding = parse_revision_findings(
        &query_task(&db.connect().unwrap(), &revision)
            .unwrap()
            .unwrap()
            .description,
    )
    .remove(0);
    finding.title = "Missing error test timeout".into();
    finding.detail.clear();
    finding.resolution_rationale = None;
    assert!(!finding_matches_origin_brief(
        &finding,
        "Report each error. Write a test for success. Set a timeout."
    ));
}

// Historical whole-card questions must remain readable and answerable after upgrade.
fn restore_legacy_scope_question(db: &WorkDb, execution: &str, question: &OperatorQuestion) {
    db.connect().unwrap().execute(
        "UPDATE operator_questions SET question_json = ?2 WHERE execution_id = ?1 AND status IN ('open', 'pending_gatekeeper')",
        params![execution, serde_json::to_string(question).unwrap()],
    ).unwrap();
}

fn legacy_scope_gatekeeper_ingress(db: &WorkDb, execution: &str, question: &OperatorQuestion, payload: &str) {
    let conn = db.connect().unwrap();
    let mut pending = PendingEvents::new();
    let mut attentions = Vec::new();
    crate::gatekeeper::ingress_operator_question_in_tx(
        &conn,
        execution,
        "legacy-scope-proposal",
        question,
        payload,
        None,
        &mut crate::gatekeeper::GatekeeperTxSinks {
            pending: &mut pending,
            preserved_attentions: &mut attentions,
        },
    )
    .unwrap();
    let id: String = conn
        .query_row(
            "SELECT id FROM operator_questions WHERE execution_id = ?1",
            [execution],
            |row| row.get(0),
        )
        .unwrap();
    link_question(&conn, execution, &id, question).unwrap();
}

#[test]
fn scope_disposition_requires_owner_confirmation() {
    for choice in [SCOPE_ACCEPT, SCOPE_FIX] {
        let mut review = high_deferred_scope(true);
        review.findings[0].severity = ReviewFindingSeverity::Medium;
        let (db, revision_id, execution_id, _) = fixture_for_review("scope-owner", &review);
        dispose(
            &db,
            &revision_id,
            &execution_id,
            "C1",
            FindingDisposition::ScopeDisposition,
        )
        .unwrap();
        assert_eq!(triggered(&db, &revision_id), vec![("C1".into(), true)]);
        let refusal = run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
            .expect_err("scope decisions cannot bypass the owner");
        assert!(
            refusal.contains(SCOPE_ACCEPT) && refusal.contains(SCOPE_FIX),
            "{refusal}"
        );

        let wrong_question = run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "scope-wrong-question",
        )
        .expect_err("scope confirmation must ask about scope, not claim the finding is wrong");
        assert!(wrong_question.contains(SCOPE_ACCEPT), "{wrong_question}");

        // Reproduce rows left by an older engine: review finished, scope
        // recorded without a confirmation, no question or attention.
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 0",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision_id])
            .unwrap();
        drop(conn);
        db.reconcile_stale_attention_signals().unwrap();
        db.reconcile_stale_attention_signals().unwrap();
        for pending in db.prepare_finding_decisions().unwrap() {
            // A failed prose call restores the evidence-bearing original.
            assert!(db.finish_finding_decision(&pending, &pending.original).unwrap());
        }
        let questions = db.list_operator_questions(&revision_id).unwrap();
        assert_eq!(questions.len(), 1, "reconciliation is idempotent");
        let question = &questions[0].question;
        assert_eq!(question.text, "Ship #42 without this work: Case left without a hunk?");
        let OperatorAnswerType::PerItemChoice {
            items,
            choices,
            bulk_labels,
            subject,
        } = &question.answer_type
        else {
            panic!("scope confirmation must be a structured PerItemChoice");
        };
        assert_eq!(choices, &[SCOPE_ACCEPT, SCOPE_FIX]);
        assert_eq!(bulk_labels, &[SCOPE_BULK_ACCEPT_ALL, SCOPE_BULK_FIX_ALL]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "C1");
        assert_eq!(items[0].severity.as_deref(), Some("medium"));
        assert_eq!(items[0].label, review.findings[0].title);
        assert!(items[0].summary.as_deref().is_some_and(|s| !s.is_empty()));
        assert!(
            items[0]
                .evidence
                .as_deref()
                .is_some_and(|e| e.contains("src/lib.rs:42"))
        );
        assert_eq!(
            items[0].source_url.as_deref(),
            Some("https://github.com/org/repo/pull/42")
        );
        assert_eq!(items[0].source_label.as_deref(), Some("PR #42"));
        assert_eq!(subject.as_ref().and_then(|s| s.pr_number), Some(42));
        let task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
        let tree = db.get_work_tree(&task.product_id).unwrap();
        let root = tree
            .chores
            .iter()
            .find(|t| Some(&t.id) == task.parent_task_id.as_ref())
            .unwrap();
        assert_eq!(
            root.navigator.as_ref().unwrap().root.as_ref().unwrap().section,
            boss_protocol::NavigatorSection::NeedsAttention
        );
        assert_eq!(
            root.navigator.as_ref().unwrap().root.as_ref().unwrap().reason_label,
            question.text
        );
        assert_ne!(root.review_section, Some(boss_protocol::ReviewSection::AiReview));

        db.answer_operator_question(
            &question.id,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("C1".into(), choice.into())]),
            },
        )
        .unwrap();
        let row = &db.list_finding_dispositions_for_work_item(&revision_id).unwrap()[0];
        assert_eq!(
            row.owner_answer.as_deref(),
            Some(if choice == SCOPE_ACCEPT {
                ANSWER_CONFIRMED
            } else {
                ANSWER_OVERTURNED
            })
        );
        let task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
        assert_eq!(
            task.status,
            if choice == SCOPE_ACCEPT {
                TaskStatus::InReview
            } else {
                TaskStatus::Todo
            },
            "confirm restores a delivered revision; reject resumes the fix"
        );
        assert!(task.description.contains(choice));
        let deferred = followups(&db, &revision_id);
        assert_eq!(deferred.len(), 1);
        if choice == SCOPE_ACCEPT {
            assert!(
                is_scheduled_followup(&deferred[0]),
                "accepted scope stays scheduled: {deferred:?}"
            );
            assert!(task.description.contains(crate::deferred_scope::DEFERRED_SCOPE_MARKER));
        } else {
            assert_eq!(deferred[0].status, TaskStatus::Archived, "rejected scope is not redone");
        }
        assert!(
            db.list_open_deferred_scope_attentions_for_product(&task.product_id)
                .unwrap()
                .is_empty()
        );
        let tree = db.get_work_tree(&task.product_id).unwrap();
        let root = tree
            .chores
            .iter()
            .find(|t| Some(&t.id) == task.parent_task_id.as_ref())
            .unwrap();
        assert_ne!(
            root.navigator.as_ref().unwrap().root.as_ref().unwrap().section,
            boss_protocol::NavigatorSection::NeedsAttention
        );
        db.reconcile_stale_attention_signals().unwrap();
        assert_eq!(db.list_operator_questions(&revision_id).unwrap().len(), 1);
    }
}

#[test]
fn two_finding_scope_decision_mixed_and_all_accept_answers() {
    let two_scope_review = || {
        ReviewResult {
        pr_url: "https://github.com/spinyfin/mono/pull/4315".into(),
        head_sha: "cafebabe".into(),
        summary: "Two scope findings.".into(),
        revision_warranted: true,
        findings: vec![
            ReviewFinding::builder()
                .id("C2")
                .sources(vec!["claude_reviewer".into()])
                .severity(ReviewFindingSeverity::High)
                .category(ReviewFindingCategory::DeferredScope)
                .file("tools/boss/engine/core/src/coordinator.rs")
                .title("Full-stack gaps (coordinator RPC routing, dispatcher/ACP turn, real-turn usage) described only in prose, no engine deferral")
                .detail("Integration tests skip coordinator RPC routing and ACP turn execution. Add an integration test or record a scope deferral.")
                .confidence(ReviewFindingConfidence::High)
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("Cite src/coordinator.rs:42 and explain what remains deferred.")
                .build(),
            ReviewFinding::builder()
                .id("C3")
                .sources(vec!["codex_reviewer".into()])
                .severity(ReviewFindingSeverity::High)
                .category(ReviewFindingCategory::DeferredScope)
                .file("tools/boss/docs/calibration.md")
                .title("Production calibration snapshot not performed and not recorded as an engine deferral")
                .detail("Production calibration snapshot requires live production database metrics. See https://github.com/spinyfin/mono/pull/4315#discussion_r987654.")
                .confidence(ReviewFindingConfidence::High)
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("Cite src/coordinator.rs:42 if production calibration cannot run here.")
                .build(),
        ],
        regression_check: RegressionCheck {
            performed: true,
            suspected_deletions: vec![],
        },
    }
    };

    // Case 1: Mixed answer — reject C2 (fix in PR), accept C3 (leave out -> deferred scope).
    {
        let review = two_scope_review();
        let (db, revision_id, execution_id, _) = fixture_for_review("mixed-per-finding", &review);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/4315' WHERE pr_url IS NOT NULL",
                [],
            )
            .unwrap();
        for (finding_id, evidence) in [
            (
                "C2",
                "Coordinator RPC routing harness is partial at src/coordinator.rs:42; left as prose in PR body.",
            ),
            (
                "C3",
                "Production calibration snapshot needs live production data unavailable in sandbox; src/coordinator.rs:42.",
            ),
        ] {
            let payload = serde_json::to_string(&FindingDispositionProposalPayload {
                finding_id: finding_id.into(),
                disposition: FindingDisposition::ScopeDisposition,
                evidence: evidence.into(),
            })
            .unwrap();
            db.submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: &format!("disp-{finding_id}"),
            })
            .unwrap()
            .unwrap();
        }

        // Worker submits blocked with the refusal's multiple-choice labels; engine upgrades it
        // to the canonical structured PerItemChoice question.
        let worker_q = OperatorQuestion {
            text: "Decide whether to leave 2 review findings out of this PR?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume(SCOPE_ACCEPT),
                OperatorChoiceOption::resume(SCOPE_FIX),
            ]),
            explanation: "Context:\nScope dispositions owed.".into(),
        };
        run_done(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(worker_q.clone()),
        )
        .unwrap();
        db.record_worker_awaiting_operator_answer(&execution_id, "needs owner", &worker_q)
            .unwrap();

        let stored = &db.list_operator_questions(&revision_id).unwrap()[0].question;
        assert!(
            !stored.text.contains("and 1 more"),
            "must never hide findings behind 'and N more': {}",
            stored.text
        );
        assert!(
            !stored.explanation.contains("Confirm if the evidence justifies"),
            "generic recommendation must be removed: {}",
            stored.explanation
        );
        let OperatorAnswerType::PerItemChoice {
            items,
            choices,
            bulk_labels,
            subject,
        } = &stored.answer_type
        else {
            panic!("expected canonical PerItemChoice, got {:?}", stored.answer_type);
        };
        assert_eq!(choices, &[SCOPE_ACCEPT, SCOPE_FIX]);
        assert_eq!(bulk_labels, &[SCOPE_BULK_ACCEPT_ALL, SCOPE_BULK_FIX_ALL]);
        assert_eq!(subject.as_ref().and_then(|s| s.pr_number), Some(4315));
        assert_eq!(items.len(), 2);

        // C2: high, automatable locally -> recommends Fix in this PR; links to the PR page.
        assert_eq!(items[0].id, "C2");
        assert_eq!(items[0].severity.as_deref(), Some("high"));
        assert!(items[0].label.contains("Full-stack gaps"));
        assert!(items[0].summary.as_deref().unwrap().contains("Integration tests skip"));
        assert!(items[0].evidence.as_deref().unwrap().contains("src/coordinator.rs:42"));
        assert_eq!(items[0].recommended_choice.as_deref(), Some(SCOPE_FIX));
        assert!(items[0].recommendation.as_deref().unwrap().contains("Automatable"));
        assert_eq!(
            items[0].source_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/4315")
        );
        assert_eq!(items[0].source_label.as_deref(), Some("PR #4315"));

        // C3: high, production calibration -> recommends Accept; links directly to review comment URL.
        assert_eq!(items[1].id, "C3");
        assert_eq!(items[1].severity.as_deref(), Some("high"));
        assert!(items[1].label.contains("Production calibration snapshot"));
        assert!(
            items[1]
                .summary
                .as_deref()
                .unwrap()
                .contains("live production database")
        );
        assert!(items[1].evidence.as_deref().unwrap().contains("live production data"));
        assert_eq!(items[1].recommended_choice.as_deref(), Some(SCOPE_ACCEPT));
        assert!(
            items[1]
                .recommendation
                .as_deref()
                .unwrap()
                .contains("requires production data")
        );
        assert_eq!(
            items[1].source_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/4315#discussion_r987654")
        );
        assert_eq!(items[1].source_label.as_deref(), Some("Review comment"));

        // Answer: fix C2 in PR, accept leaving C3 out.
        db.answer_operator_question(
            &stored.id,
            OperatorAnswer::PerItemChoice {
                choices: BTreeMap::from([("C2".into(), SCOPE_FIX.into()), ("C3".into(), SCOPE_ACCEPT.into())]),
            },
        )
        .unwrap();

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        let c2 = rows.iter().find(|r| r.finding_id == "C2").unwrap();
        let c3 = rows.iter().find(|r| r.finding_id == "C3").unwrap();
        assert_eq!(c2.owner_answer.as_deref(), Some(ANSWER_OVERTURNED));
        assert_eq!(c3.owner_answer.as_deref(), Some(ANSWER_CONFIRMED));

        // Revision resumed into Todo with ONLY C2 under Required to fix, and C3 recorded as deferred scope.
        let task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Todo);
        let (_, required_section) = task
            .description
            .split_once("### Required to fix in this PR (in scope)")
            .expect("required-to-fix section missing");
        let (only_required, accepted_section) = required_section
            .split_once("### Accepted as deferred scope")
            .expect("accepted-deferred section missing");
        assert!(
            only_required.contains("C2"),
            "rejected C2 must be in scope: {only_required}"
        );
        assert!(
            !only_required.contains("C3"),
            "accepted C3 must NOT be in fix scope: {only_required}"
        );
        assert!(accepted_section.contains("C3"), "{accepted_section}");
        assert!(accepted_section.contains("live production data"), "{accepted_section}");

        let deferred: Vec<Task> = followups(&db, &revision_id)
            .into_iter()
            .filter(is_scheduled_followup)
            .collect();
        assert_eq!(deferred.len(), 1, "only accepted C3 should stay scheduled");
        assert!(deferred[0].name.contains("C3"));
        assert!(deferred[0].description.contains("live production data"));
    }

    // Case 2: All-accept via bulk convenience label `"Accept all"` on a recovered in_review revision.
    {
        let review = two_scope_review();
        let (db, revision_id, execution_id, _) = fixture_for_review("all-accept-bulk", &review);
        for (finding_id, evidence) in [
            ("C2", "Tracked separately at src/coordinator.rs:42."),
            ("C3", "Production data unavailable at src/coordinator.rs:42."),
        ] {
            let payload = serde_json::to_string(&FindingDispositionProposalPayload {
                finding_id: finding_id.into(),
                disposition: FindingDisposition::ScopeDisposition,
                evidence: evidence.into(),
            })
            .unwrap();
            db.submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: &format!("disp-{finding_id}"),
            })
            .unwrap()
            .unwrap();
        }
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision_id])
            .unwrap();
        drop(conn);
        db.reconcile_stale_attention_signals().unwrap();
        let stored = &db.list_operator_questions(&revision_id).unwrap()[0].question;

        // Existing single-choice bulk CLI path folds `"Accept all"` into per-item accept for both.
        db.answer_operator_question(
            &stored.id,
            OperatorAnswer::MultipleChoice {
                value: SCOPE_BULK_ACCEPT_ALL.into(),
            },
        )
        .unwrap();

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert!(rows.iter().all(|r| r.owner_answer.as_deref() == Some(ANSWER_CONFIRMED)));
        let task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::InReview);
        let deferred = followups(&db, &revision_id);
        assert_eq!(deferred.len(), 2, "both accepted findings get a follow-up");
        assert!(deferred.iter().all(is_scheduled_followup));
        assert!(deferred.iter().any(|task| task.name.contains("C2")));
        assert!(deferred.iter().any(|task| task.name.contains("C3")));
    }

    // Case 3: Ambiguous finding with no basis gets explicit "No recommendation." and no recommended_choice.
    {
        let (rec, choice) = scope_finding_recommendation(
            Some(
                &ParsedRevisionFinding::builder()
                    .id("C9")
                    .severity(ReviewFindingSeverity::Medium)
                    .sources(vec!["claude_reviewer".into()])
                    .title("Rename helper module")
                    .detail("Consider renaming the helper module for clarity.")
                    .file("src/helper.rs")
                    .build(),
            ),
            "src/helper.rs:10 keeps the existing module name.",
        );
        assert_eq!(rec, "No recommendation.");
        assert_eq!(choice, None);
    }

    // A test-writing finding that merely mentions a production database is still automatable.
    {
        let (rec, choice) = scope_finding_recommendation(
            Some(
                &ParsedRevisionFinding::builder()
                    .id("C10")
                    .severity(ReviewFindingSeverity::Medium)
                    .sources(vec!["claude_reviewer".into()])
                    .title("Add a test for the importer")
                    .detail("Add a test covering the importer against a production database dump fixture.")
                    .file("src/importer.rs")
                    .build(),
            ),
            "src/importer.rs:10 already has a fixture.",
        );
        assert_eq!(rec, "Automatable in this PR.");
        assert_eq!(choice, Some(SCOPE_FIX));
    }

    // Reviewer production-data wording contradicted by worker evidence is not a verdict.
    {
        let (rec, choice) = scope_finding_recommendation(
            Some(
                &ParsedRevisionFinding::builder()
                    .id("C11")
                    .severity(ReviewFindingSeverity::High)
                    .sources(vec!["claude_reviewer".into()])
                    .title("Capture production calibration")
                    .detail("Production calibration snapshot requires live production database metrics.")
                    .file("docs/calibration.md")
                    .build(),
            ),
            "Production data is not needed; a local fixture covers this at docs/calibration.md:3.",
        );
        assert_eq!(rec, "No recommendation.");
        assert_eq!(choice, None);
    }

    // Worker evidence alone is an attributed note, never a recommended choice.
    {
        let (rec, choice) = scope_finding_recommendation(
            Some(
                &ParsedRevisionFinding::builder()
                    .id("C12")
                    .severity(ReviewFindingSeverity::Medium)
                    .sources(vec!["claude_reviewer".into()])
                    .title("Rename helper module")
                    .detail("Consider renaming the helper module for clarity.")
                    .file("src/helper.rs")
                    .build(),
            ),
            "Needs live production data at src/helper.rs:10.",
        );
        assert_eq!(rec, "Worker states this needs production data.");
        assert_eq!(choice, None);
    }

    // A non-test code fix that merely mentions production data gets no directional recommendation.
    {
        let (rec, choice) = scope_finding_recommendation(
            Some(
                &ParsedRevisionFinding::builder()
                    .id("C13")
                    .severity(ReviewFindingSeverity::Medium)
                    .sources(vec!["codex_reviewer".into()])
                    .title("Redact production data from logs")
                    .detail("Ensure log lines strip sensitive fields before writing.")
                    .file("src/logging.rs")
                    .build(),
            ),
            "src/logging.rs:20 logs only structured keys.",
        );
        assert_eq!(rec, "No recommendation.");
        assert_eq!(choice, None);
    }

    // A negated reviewer requirement does not recommend Accept.
    {
        let (rec, choice) = scope_finding_recommendation(
            Some(
                &ParsedRevisionFinding::builder()
                    .id("C14")
                    .severity(ReviewFindingSeverity::Medium)
                    .sources(vec!["codex_reviewer".into()])
                    .title("Redact production data from logs")
                    .detail("This does not require production data; sanitize the formatter directly.")
                    .file("src/logging.rs")
                    .build(),
            ),
            "src/logging.rs:20 logs only structured keys.",
        );
        assert_eq!(rec, "No recommendation.");
        assert_eq!(choice, None);
    }

    // Conflicting reviewer signals (integration test + live production/credentials) suppress direction.
    {
        let (rec, choice) = scope_finding_recommendation(
            Some(
                &ParsedRevisionFinding::builder()
                    .id("C15")
                    .severity(ReviewFindingSeverity::High)
                    .sources(vec!["codex_reviewer".into()])
                    .title("Run the integration test against the live production database; requires credentials")
                    .detail("Verify schema compatibility against the live production database.")
                    .file("tests/integration.rs")
                    .build(),
            ),
            "Sandbox lacks production credentials at tests/integration.rs:10.",
        );
        assert_eq!(rec, "No recommendation.");
        assert_eq!(choice, None);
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
fn scope_disposition_files_a_gated_followup_before_any_answer() {
    let (db, revision, execution, _) = fixture_for_review("eager-followup", &stall_timeout_review());
    dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();

    let filed = followups(&db, &revision);
    assert_eq!(filed.len(), 1);
    assert!(is_scheduled_followup(&filed[0]), "{filed:?}");
    assert!(filed[0].name.contains("Missing stall timeout"), "{}", filed[0].name);
    assert!(filed[0].description.contains("Track the remaining 159 procedures"));
    assert!(
        db.list_open_deferred_scope_attentions_for_product(&filed[0].product_id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn followup_naming_its_finding_is_linked_whatever_its_wording() {
    let (db, revision, execution, _) = fixture_for_review("marker-link", &stall_timeout_review());
    let declared = declare_scope(&db, &revision, &execution, Some("C1"), "remaining groups");
    dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();

    let filed = followups(&db, &revision);
    assert_eq!(filed.len(), 1, "the declared follow-up is not duplicated: {filed:?}");
    assert_eq!(filed[0].id, declared);
}

#[test]
fn declaring_a_finding_after_its_disposition_reuses_the_engine_followup() {
    let (db, revision, execution, _) = fixture_for_review("declare-after", &stall_timeout_review());
    dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();
    let engine_filed = followups(&db, &revision).remove(0);

    let declared = declare_scope(&db, &revision, &execution, Some("C1"), "remaining groups");

    assert_eq!(declared, engine_filed.id);
    assert_eq!(followups(&db, &revision).len(), 1);
}

/// `boss propose deferred-scope`, returning the follow-up it applied to.
fn declare_scope(db: &WorkDb, task: &str, execution: &str, finding: Option<&str>, summary: &str) -> String {
    let payload = serde_json::to_string(&boss_protocol::DeferredScopeProposalPayload {
        finding: finding.map(str::to_owned),
        summary: summary.into(),
        reason: "Split review".into(),
    })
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
    .expect("deferred_scope proposal produces a follow-up")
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
        dispose(&db, &revision, &execution, "C1", FindingDisposition::ScopeDisposition).unwrap();
        if !tracked {
            drop_scope_followups(&db);
        }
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
                    value: format!("C1={SCOPE_ACCEPT}"),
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
