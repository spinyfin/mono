use super::tests::{dispose, medium_findings, run_done, triggered};
use super::*;
use crate::finding_dispositions::tests::fixture_for_review;
use boss_pr_review::ReviewFindingResolution;
use boss_protocol::OperatorAnswer;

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
        let question = build_decision_question(&owed, &titles);
        drop(conn);
        run_done(&db, &task, &execution, RunDoneOutcome::Blocked, Some(question.clone())).unwrap();
        db.record_worker_awaiting_operator_answer(&execution, "needs owner", &question)
            .unwrap();
        let question = &db.list_operator_questions(&task).unwrap()[0].question;
        db.answer_operator_question(
            &question.id,
            OperatorAnswer::MultipleChoice {
                value: CONFIRM_SCOPE.into(),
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
    review.findings[0].resolution_rationale = Some("Cite mono#3780 and src/lib.rs:42.".into());
    review.findings[1].severity = ReviewFindingSeverity::High;
    let (db, task, execution, _) = fixture_for_review("mixed", &review);
    dispose(&db, &task, &execution, "f_1", FindingDisposition::ScopeDisposition).unwrap();
    dispose(&db, &task, &execution, "f_2", FindingDisposition::RejectedPremise).unwrap();
    let conn = db.connect().unwrap();
    let (owed, titles) = owed_rejections(&conn, &task).unwrap();
    let question = build_decision_question(&owed, &titles);
    assert!(question.text.contains("scope dispositions") && question.text.contains("wrongly raised"));
    assert!(matches_choices(&question, (CONFIRM_MIXED, REJECT_MIXED)));
    assert!(question.explanation.contains("Scope dispositions:\n- f_1 [medium] Finding 1 (scope_disposition, round 2)\n  Finding: Detail.\n  Evidence:"), "{}", question.explanation);
    assert!(
        question.explanation.contains(
            "Rejected findings:\n- f_2 [high] Finding 2 (rejected_premise, round 2)\n  Finding: Detail.\n  Evidence:"
        ),
        "{}",
        question.explanation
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
    let decision = build_decision_question(&owed, &titles);
    assert!(decision.explanation.ends_with("- C2 [medium] Missing empty-input coverage (scope_disposition, round 1)\n  Finding: Add a test for the empty-input branch in src/parser.rs.\n  Evidence: The parser changes are handled separately in mono#4200, src/parser.rs:42."));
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
