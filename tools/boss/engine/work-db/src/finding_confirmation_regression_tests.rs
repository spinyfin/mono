use super::tests::{dispose, high_deferred_scope, medium_findings, run_done, triggered};
use super::*;
use crate::WorkItem;
use crate::finding_dispositions::tests::fixture_for_review;
use boss_pr_review::ReviewFindingResolution;
use boss_protocol::{
    FindingDispositionProposalPayload, OperatorAnswer, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, OperatorQuestionView,
    ProposalKind,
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
    assert!(question.text.contains("leave 1 finding(s) out of this PR"));
    assert!(question.text.contains("confirm 1 other finding(s) were wrongly raised"));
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
    assert!(question.explanation.contains("records it as deferred scope"));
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
        SELECT 'good_root', product_id, 'chore', 'Good root', '', 'in_review', 'https://github.com/org/repo/pull/43', created_at, updated_at FROM tasks WHERE id = ?1", [&task]).unwrap();
    conn.execute("INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_at, updated_at)
        SELECT 'good_revision', product_id, kind, 'Good revision', description, status, 'good_root', created_at, updated_at FROM tasks WHERE id = ?1", [&task]).unwrap();
    conn.execute("INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at)
        SELECT 'good_execution', 'good_revision', kind, status, repo_remote_url, created_at, started_at FROM work_executions WHERE id = ?1", [&execution]).unwrap();
    conn.execute("INSERT INTO pr_review_finding_dispositions (id, proposal_id, work_item_id, finding_id, severity, disposition, evidence, triggered_confirmation, created_at, updated_at)
        SELECT 'good_disposition', 'good_proposal', 'good_revision', finding_id, severity, disposition, evidence, triggered_confirmation, created_at, updated_at FROM pr_review_finding_dispositions WHERE work_item_id = ?1", [&task]).unwrap();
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
    assert_eq!(db.list_operator_questions("good_revision").unwrap().len(), 1);
    assert_eq!(
        query_task(&db.connect().unwrap(), &task).unwrap().unwrap().status,
        TaskStatus::InReview
    );
    db.reconcile_stale_attention_signals().unwrap();
    assert_eq!(db.list_operator_questions("good_revision").unwrap().len(), 1);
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
    let deferred = db
        .list_open_deferred_scope_attentions_for_product(&task_row.product_id)
        .unwrap();
    assert_eq!(deferred.len(), 1, "only the accepted scope finding is deferred");
    assert!(deferred[0].item.title.contains("f_1"));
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
    let task_row = query_task(&db.connect().unwrap(), &task).unwrap().unwrap();
    let deferred = db
        .list_open_deferred_scope_attentions_for_product(&task_row.product_id)
        .unwrap();
    assert_eq!(deferred.len(), 1, "one finding must produce one deferral");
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
