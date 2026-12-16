//! Scope gate between a review verdict and revision filing: ordinary findings
//! still mint a revision; scope-expanding findings become one Needs Attention
//! decision; a dropped finding is not raised again on the same PR.

use boss_protocol::{
    CreateExecutionInput, ExecutionKind, ExecutionStatus, OperatorAnswer, ProposalKind, ReviewBatchMemberRole,
    ReviewBatchMemberStatus, ReviewBatchPhase, Task, TaskKind, TaskStatus, WorkItem,
};

use super::{batch_input, bind_open_pr, raw};
use crate::test_support::{
    apply_review_verdict as apply_verdict, create_test_chore_manual, create_test_product, open_db,
};
use crate::work::{
    CHOICE_FOLLOW_UP, CHOICE_IN_SCOPE, CHOICE_OUT_OF_SCOPE, CREATED_VIA_PREFIX, FakePrStateChecker, PrOpenState,
    REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, ReviewBatchMemberCreateInput, SubmitWorkerProposalInput, WorkDb,
};
use rusqlite::{OptionalExtension, params};

fn read_task(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected task, got {other:?}"),
    }
}

fn open_head(sha: &str) -> FakePrStateChecker {
    FakePrStateChecker::always(PrOpenState::Open).with_head_sha(sha)
}

fn member(
    role: ReviewBatchMemberRole,
    execution_id: Option<String>,
    status: ReviewBatchMemberStatus,
) -> ReviewBatchMemberCreateInput {
    ReviewBatchMemberCreateInput::builder()
        .attempt(1)
        .provider_effort("medium")
        .requested_driver(match role {
            ReviewBatchMemberRole::AgyReviewer => "agy",
            ReviewBatchMemberRole::ClaudeReviewer => "claude",
            ReviewBatchMemberRole::CodexReviewer => "codex",
            ReviewBatchMemberRole::GrokReviewer => "grok",
            ReviewBatchMemberRole::Supervisor => "claude",
            ReviewBatchMemberRole::PostMergeReviewer => "claude",
        })
        .resolved_model("test-model")
        .role(role)
        .status(status)
        .maybe_execution_id(execution_id)
        .build()
}

/// Move a batch to `supervising`, first giving every `reported` leaf that was
/// seeded without a report the accepted report a real leaf has: one finding,
/// which the engine ids `<role>-1`. Verdict validation checks citations against
/// those stored reports, so the fixture verdicts below cite `claude-1`.
fn force_batch_supervising(db: &WorkDb, batch_id: &str) {
    let batch = db.review_batch(batch_id).unwrap().unwrap();
    let members = db.review_batch_members(batch_id).unwrap();
    let conn = raw(db);
    for member in members {
        let (true, None, Some(execution_id)) = (
            member.status == ReviewBatchMemberStatus::Reported,
            member.report_proposal_id.as_ref(),
            member.execution_id.as_ref(),
        ) else {
            continue;
        };
        let proposal_id = format!("prop-report-{}", member.id);
        let payload = serde_json::json!({
            "batch_id": batch_id, "target_sha": batch.target_sha,
            "report": {
                "batch_id": batch_id, "pr_url": batch.pr_url, "target_sha": batch.target_sha,
                "phase": "pre_merge", "summary": "One defect.",
                "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
                "findings": [{
                    "id": format!("{}-1", member.role.as_str().trim_end_matches("_reviewer")),
                    "severity": "high", "category": "correctness", "confidence": "high",
                    "file": "src/lib.rs", "title": "Unchecked index", "problem": "p", "impact": "i",
                    "suggested_fix": "f", "static_evidence": "e", "needs_runtime_verification": false
                }]
            }
        });
        conn.execute(
            "INSERT INTO worker_proposals
                 (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
             VALUES (?1, ?2, (SELECT work_item_id FROM work_executions WHERE id = ?2),
                     'review_report', ?3, ?1, 'applied', '0')",
            rusqlite::params![proposal_id, execution_id, payload.to_string()],
        )
        .unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members SET report_proposal_id = ?1 WHERE id = ?2",
            rusqlite::params![proposal_id, member.id],
        )
        .unwrap();
    }
    conn.execute(
        "UPDATE pr_review_batches SET status = 'supervising' WHERE id = ?1",
        rusqlite::params![batch_id],
    )
    .unwrap();
}

fn mixed_verdict_payload(batch_id: &str, target_sha: &str) -> String {
    format!(
        r#"{{"batch_id":"{batch_id}","verdict":{{"batch_id":"{batch_id}","pr_url":"{}","target_sha":"{target_sha}","phase":"pre_merge","summary":"One ordinary defect and one scope-expanding finding.","revision_warranted":true,"findings":[{{"id":"C1","severity":"high","category":"correctness","confidence":"high","file":"src/lib.rs","title":"Unchecked index","detail":"Out of bounds read.","sources":["claude-1"]}},{{"id":"C2","severity":"high","category":"correctness","confidence":"high","file":"src/store.rs","title":"Stored repechage bouts would duplicate on re-sync","detail":"Reconcile stored bouts.","sources":["claude-1"],"scope_expanding":true,"scope_reason":"A+C"}}],"contradictions":[]}}}}"#,
        super::PR_URL
    )
}

fn scoped_only_verdict_payload(batch_id: &str, target_sha: &str) -> String {
    format!(
        r#"{{"batch_id":"{batch_id}","verdict":{{"batch_id":"{batch_id}","pr_url":"{}","target_sha":"{target_sha}","phase":"pre_merge","summary":"One scope-expanding finding.","revision_warranted":true,"findings":[{{"id":"C2","severity":"high","category":"correctness","confidence":"high","file":"src/store.rs","title":"Stored repechage bouts would duplicate on re-sync","detail":"Reconcile stored bouts.","sources":["claude-1"],"scope_expanding":true,"scope_reason":"A+C"}}],"contradictions":[]}}}}"#,
        super::PR_URL
    )
}

fn ordinary_verdict_payload(batch_id: &str, target_sha: &str) -> String {
    format!(
        r#"{{"batch_id":"{batch_id}","verdict":{{"batch_id":"{batch_id}","pr_url":"{}","target_sha":"{target_sha}","phase":"pre_merge","summary":"One high-severity defect.","revision_warranted":true,"findings":[{{"id":"C1","severity":"high","category":"correctness","confidence":"high","file":"src/lib.rs","title":"Unchecked index","detail":"Out of bounds read.","sources":["claude-1"]}}],"contradictions":[]}}}}"#,
        super::PR_URL
    )
}

fn live_scope_decision_id(db: &WorkDb, cycle_root_id: &str) -> Option<String> {
    raw(db)
        .query_row(
            "SELECT id FROM tasks
             WHERE created_via LIKE ?1
               AND deleted_at IS NULL
               AND status NOT IN ('done', 'archived')
             ORDER BY created_at ASC, id ASC LIMIT 1",
            params![format!("{CREATED_VIA_PREFIX}{cycle_root_id}:%")],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

fn open_review_root(db: &WorkDb) -> String {
    let product = create_test_product(db);
    let cycle_root = create_test_chore_manual(db, product.id, "review target");
    bind_open_pr(db, &cycle_root.id);
    cycle_root.id
}

fn stage_verdict_on(
    db: &WorkDb,
    cycle_root_id: &str,
    target_sha: &str,
    payload: impl Fn(&str, &str) -> String,
    idempotency_key: &str,
) -> String {
    let supervisor = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(cycle_root_id.to_owned())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let claude = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(cycle_root_id.to_owned())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let (batch, _) = db
        .create_review_batch(
            batch_input(cycle_root_id.to_owned(), target_sha, ReviewBatchPhase::PreMerge),
            &[
                member(
                    ReviewBatchMemberRole::ClaudeReviewer,
                    Some(claude.id),
                    ReviewBatchMemberStatus::Reported,
                ),
                member(
                    ReviewBatchMemberRole::Supervisor,
                    Some(supervisor.id.clone()),
                    ReviewBatchMemberStatus::Pending,
                ),
            ],
        )
        .unwrap();
    force_batch_supervising(db, &batch.id);
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: &supervisor.id,
        work_item_id: cycle_root_id,
        kind: ProposalKind::ReviewVerdict,
        payload_json: &payload(&batch.id, target_sha),
        idempotency_key,
    })
    .unwrap()
    .unwrap()
    .proposal
    .id
}

fn stage_verdict(
    db: &WorkDb,
    target_sha: &str,
    payload: impl Fn(&str, &str) -> String,
    idempotency_key: &str,
) -> (String, String) {
    let cycle_root_id = open_review_root(db);
    let proposal_id = stage_verdict_on(db, &cycle_root_id, target_sha, payload, idempotency_key);
    (cycle_root_id, proposal_id)
}

#[test]
fn mixed_verdict_files_ordinary_revision_and_one_scope_decision() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-sha", mixed_verdict_payload, "mixed-verdict");
    // The PR's own title differs from the work item's name; the card must use it.
    let implementation = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    db.set_execution_pr_title_before(&implementation.id, "Add bracket seeding")
        .unwrap();

    let created = apply_verdict(&db, &proposal_id, &open_head("head-sha"))
        .unwrap()
        .expect("ordinary findings must still mint a revision");
    let revision = read_task(&db, &created);
    assert_eq!(revision.kind, TaskKind::Revision);
    assert!(
        revision.description.contains("Unchecked index"),
        "{}",
        revision.description
    );
    assert!(
        !revision
            .description
            .contains("Stored repechage bouts would duplicate on re-sync"),
        "scope-expanding findings must not land in the automatic revision: {}",
        revision.description
    );

    let decision_id = live_scope_decision_id(&db, &root_id).expect("mixed verdict must file one decision");
    let decision = read_task(&db, &decision_id);
    assert_eq!(decision.status, TaskStatus::Blocked);
    assert_eq!(decision.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(read_task(&db, &root_id).status, TaskStatus::InReview);

    // The card names the PR by number and title (not the work item's name, and
    // not the finding).
    assert_eq!(decision.name, "Scope decision for PR #42: Add bracket seeding");
    assert!(!decision.name.contains("review target"), "{}", decision.name);

    // The owner and PR links are persisted on the decision row itself.
    let (row_owner, row_pr_url, row_pr_title): (String, Option<String>, Option<String>) = raw(&db)
        .query_row(
            "SELECT work_item_id, pr_url, pr_title FROM pr_review_scope_decisions WHERE decision_task_id = ?1",
            params![decision_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(row_owner, root_id);
    assert_eq!(row_pr_url.as_deref(), Some(super::PR_URL));
    assert_eq!(row_pr_title.as_deref(), Some("Add bracket seeding"));
    let owner = read_task(&db, &root_id);
    assert_eq!(
        decision.pr_url, None,
        "the subject link must not bind the chore to a PR"
    );
    // Even a legacy display-only binding must not skew cross-PR CI history.
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
            params![super::PR_URL, decision_id],
        )
        .unwrap();
    assert!(
        db.list_product_pr_ci_snapshots(&owner.product_id, &root_id)
            .unwrap()
            .iter()
            .all(|snapshot| snapshot.work_item_id != decision_id)
    );
    raw(&db)
        .execute(
            "DELETE FROM schema_migrations WHERE id = '20261202_0929_review_scope_unbind_chores'",
            [],
        )
        .unwrap();
    let upgraded = WorkDb::open(db.path().to_path_buf()).unwrap();
    assert_eq!(read_task(&upgraded, &decision_id).pr_url, None);
    assert_eq!(read_task(&upgraded, &root_id).pr_url.as_deref(), Some(super::PR_URL));
    assert!(read_task(&upgraded, &decision_id).operator_question.is_some());
    assert!(
        upgraded
            .list_product_pr_ci_snapshots(&owner.product_id, &root_id)
            .unwrap()
            .iter()
            .all(|snapshot| snapshot.work_item_id != decision_id)
    );
    assert_eq!(
        decision.origin_task_short_id, owner.short_id,
        "the decision task row records the owning work item"
    );
    assert_eq!(decision.origin_pr_number, Some(42));
    assert_eq!(decision.parent_task_id, None);
    assert!(
        db.list_pr_binding_repair_candidates()
            .unwrap()
            .iter()
            .all(|candidate| candidate.task_id != decision_id),
        "a display-only PR reference must not enter binding repair"
    );
    assert_eq!(
        db.other_work_item_bound_to_pr(super::PR_URL, &root_id).unwrap(),
        None,
        "the decision chore must not count as a second holder of the owner's PR"
    );
    let by_pr = db.find_work_items_by_pr(42).unwrap();
    assert_eq!(by_pr.len(), 1, "by-pr still has a single owner");
    assert_eq!(by_pr[0].owner.id, root_id);
    assert!(
        !db.list_chores_pending_merge_check()
            .unwrap()
            .iter()
            .any(|row| row.work_item_id == decision_id),
        "the merge poller must skip the display-only PR reference"
    );
    assert!(
        !decision.name.contains("repechage"),
        "the title must not repeat the finding: {}",
        decision.name
    );

    let preparing = db.list_operator_questions(&decision_id).unwrap();
    assert!(preparing[0].question.preparing);
    assert!(
        preparing[0]
            .question
            .explanation
            .starts_with("This finding was left out of the automatic revision."),
        "{}",
        preparing[0].question.explanation
    );
    let pending = db.prepare_finding_decisions().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].context["pr_title"], "Add bracket seeding");
    assert!(db.finish_finding_decision(&pending[0], &pending[0].original).unwrap());

    let questions = db.list_operator_questions(&decision_id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    let question = &questions[0].question;
    assert_eq!(
        question.text,
        "A review finding goes beyond what PR #42 set out to do. What should happen to it?"
    );
    assert_eq!(decision.blocked_detail.as_deref(), Some(question.text.as_str()));
    assert!(
        question
            .explanation
            .starts_with("This finding was left out of the automatic revision."),
        "{}",
        question.explanation
    );
    assert!(
        !question.explanation.contains("repechage"),
        "the finding is stated once, on the item: {}",
        question.explanation
    );
    match &questions[0].question.answer_type {
        boss_protocol::OperatorAnswerType::PerItemChoice {
            items,
            choices,
            subject,
            ..
        } => {
            assert_eq!(
                subject,
                &Some(boss_protocol::OperatorQuestionSubject {
                    pr_number: Some(42),
                    pr_url: Some(super::PR_URL.to_owned()),
                    work_item_id: Some(root_id.clone()),
                    work_item_name: Some("review target".to_owned()),
                })
            );
            assert_eq!(items.len(), 1);
            // The id stays the answer key; the label the human reads carries no
            // raw id or scope-reason token.
            assert_eq!(items[0].id, "C2");
            assert_eq!(items[0].label, "Stored repechage bouts would duplicate on re-sync");
            assert_eq!(items[0].file.as_deref(), Some("src/store.rs"));
            assert_eq!(items[0].detail.as_deref(), Some("Reconcile stored bouts."));
            assert_eq!(
                choices.iter().map(String::as_str).collect::<Vec<_>>(),
                vec![CHOICE_IN_SCOPE, CHOICE_OUT_OF_SCOPE, CHOICE_FOLLOW_UP]
            );
        }
        other => panic!("expected per-item choice, got {other:?}"),
    }
    let verdict = db
        .latest_review_verdict(&root_id)
        .unwrap()
        .expect("apply must record the verdict");
    assert_eq!(
        verdict.gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
        "scope-expanding findings still count toward the cycle badge"
    );
}

#[test]
fn verdict_with_no_scope_expanding_findings_raises_no_decision() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-sha", ordinary_verdict_payload, "ordinary-only");

    apply_verdict(&db, &proposal_id, &open_head("head-sha"))
        .unwrap()
        .expect("ordinary findings still mint a revision");
    assert!(live_scope_decision_id(&db, &cycle_root_id).is_none());
}

#[test]
fn scoped_only_verdict_files_a_decision_and_no_revision() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-sha", scoped_only_verdict_payload, "scoped-only");

    let created = apply_verdict(&db, &proposal_id, &open_head("head-sha")).unwrap();
    assert!(created.is_none(), "scope-expanding findings must not mint a revision");
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).expect("scoped verdict must file a decision");
    assert_eq!(read_task(&db, &decision_id).status, TaskStatus::Blocked);
    assert_eq!(read_task(&db, &cycle_root_id).status, TaskStatus::InReview);
    let verdict = db
        .latest_review_verdict(&cycle_root_id)
        .unwrap()
        .expect("apply must record the verdict");
    assert_eq!(
        verdict.gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
        "a scoped-only high finding must not look like a clean review"
    );
}

#[test]
fn dropped_scope_finding_is_not_reraised_on_the_next_round() {
    let (_dir, db) = open_db();
    let cycle_root_id = open_review_root(&db);
    let first_proposal = stage_verdict_on(
        &db,
        &cycle_root_id,
        "head-a",
        scoped_only_verdict_payload,
        "scope-round-1",
    );
    apply_verdict(&db, &first_proposal, &open_head("head-a")).unwrap();
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).expect("first round files a decision");
    db.answer_operator_question(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_OUT_OF_SCOPE.to_owned())]),
        },
    )
    .unwrap();
    assert_eq!(read_task(&db, &decision_id).status, TaskStatus::Archived);
    assert!(
        read_task(&db, &cycle_root_id)
            .description
            .contains("Review scope decision"),
        "the decision must show on the work item"
    );

    let second_proposal = stage_verdict_on(
        &db,
        &cycle_root_id,
        "head-b",
        scoped_only_verdict_payload,
        "scope-round-2",
    );
    let created = apply_verdict(&db, &second_proposal, &open_head("head-b")).unwrap();
    assert!(created.is_none(), "dropped findings must not mint a revision");
    assert!(
        live_scope_decision_id(&db, &cycle_root_id).is_none(),
        "a dropped finding must not be re-raised"
    );
    let dropped = db.dropped_review_scope_findings(&cycle_root_id).unwrap();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].title, "Stored repechage bouts would duplicate on re-sync");
}

#[test]
fn in_scope_scope_gate_answer_mints_a_revision() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-sha", scoped_only_verdict_payload, "in-scope-answer");
    apply_verdict(&db, &proposal_id, &open_head("head-sha")).unwrap();
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_IN_SCOPE.to_owned())]),
        },
        &open_head("head-sha"),
    )
    .unwrap();
    let conn = raw(&db);
    let mut stmt = conn
        .prepare("SELECT id FROM tasks WHERE kind = 'revision' AND deleted_at IS NULL AND parent_task_id = ?1")
        .unwrap();
    let revision_ids: Vec<String> = stmt
        .query_map(params![cycle_root_id], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    drop(stmt);
    drop(conn);
    assert_eq!(
        revision_ids.len(),
        1,
        "answering 'In scope' on a scoped-only verdict must mint exactly one revision, got: {revision_ids:?}"
    );
    let revision_id = revision_ids[0].clone();
    let revision = read_task(&db, &revision_id);
    assert!(
        revision
            .description
            .contains("Stored repechage bouts would duplicate on re-sync"),
        "{}",
        revision.description
    );
    let verdict = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    assert_eq!(verdict.revision_task_id.as_deref(), Some(revision_id.as_str()));
    assert_eq!(verdict.revision_skip_reason, None);
}

#[test]
fn follow_up_scope_gate_answer_mints_separate_work() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-sha", scoped_only_verdict_payload, "follow-up-answer");
    apply_verdict(&db, &proposal_id, &open_head("head-sha")).unwrap();
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
        &open_head("head-sha"),
    )
    .unwrap();
    let followup_id: String = raw(&db)
        .query_row(
            "SELECT id FROM tasks WHERE kind IN ('followup', 'chore') AND deleted_at IS NULL
             AND created_via LIKE 'pr_review:scope-followup:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(followup_id, decision_id);
}

#[test]
fn per_finding_dispositions_partition_revision_followup_and_dropped_on_one_card() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-multi", three_scoped_payload, "multi-scoped");
    apply_verdict(&db, &proposal_id, &open_head("head-multi")).unwrap();
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).expect("decision chore must exist");

    // Before answering, all three findings appear as unanswered in durable metrics.
    let before = db
        .review_scope_stats(&crate::work::ReviewScopeStatsFilter::default())
        .unwrap();
    assert_eq!(before.totals.decisions_raised, 1);
    assert_eq!(before.totals.findings_held, 3);
    assert_eq!(before.totals.by_answer.unanswered, 3);
    assert_eq!(before.totals.by_trigger.a, 1);
    assert_eq!(before.totals.by_trigger.b, 1);
    assert_eq!(before.totals.by_trigger.c, 1);
    assert_eq!(before.totals.by_trigger.d, 1);

    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([
                ("C1".to_owned(), CHOICE_IN_SCOPE.to_owned()),
                ("C2".to_owned(), CHOICE_OUT_OF_SCOPE.to_owned()),
                ("C3".to_owned(), CHOICE_FOLLOW_UP.to_owned()),
            ]),
        },
        &open_head("head-multi"),
    )
    .unwrap();

    // Revision contains ONLY C1.
    let revision_id: String = raw(&db)
        .query_row(
            "SELECT id FROM tasks WHERE kind = 'revision' AND deleted_at IS NULL AND parent_task_id = ?1",
            params![cycle_root_id],
            |row| row.get(0),
        )
        .unwrap();
    let revision = read_task(&db, &revision_id);
    assert!(
        revision.description.contains("Add Slack webhook"),
        "{}",
        revision.description
    );
    assert!(
        !revision.description.contains("Stored repechage bouts"),
        "{}",
        revision.description
    );
    assert!(
        !revision.description.contains("Refactor adjacent pipeline"),
        "{}",
        revision.description
    );

    // Follow-up contains ONLY C3.
    let followup_id: String = raw(&db)
        .query_row(
            "SELECT id FROM tasks WHERE deleted_at IS NULL AND created_via LIKE 'pr_review:scope-followup:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let followup = read_task(&db, &followup_id);
    assert!(
        followup.description.contains("Refactor adjacent pipeline"),
        "{}",
        followup.description
    );
    assert!(
        !followup.description.contains("Add Slack webhook"),
        "{}",
        followup.description
    );
    assert!(
        !followup.description.contains("Stored repechage bouts"),
        "{}",
        followup.description
    );

    // Metrics reflect all three individual dispositions and a non-null median TTA.
    let after = db
        .review_scope_stats(&crate::work::ReviewScopeStatsFilter::default())
        .unwrap();
    assert_eq!(after.totals.by_answer.in_scope, 1);
    assert_eq!(after.totals.by_answer.dropped, 1);
    assert_eq!(after.totals.by_answer.follow_up, 1);
    assert_eq!(after.totals.by_answer.unanswered, 0);
    assert!(after.totals.median_time_to_answer_secs.is_some());

    // Later-round brief context includes dropped (C2), follow-up (C3), and pending in-scope (C1).
    let prior = db.dropped_review_scope_findings(&cycle_root_id).unwrap();
    assert_eq!(
        prior.len(),
        3,
        "expected all three prior decisions in context: {prior:?}"
    );
}

#[test]
fn ordinary_high_finding_sharing_dropped_title_is_never_suppressed() {
    let (_dir, db) = open_db();
    let cycle_root_id = open_review_root(&db);
    let first_proposal = stage_verdict_on(
        &db,
        &cycle_root_id,
        "head-1",
        scoped_only_verdict_payload,
        "drop-title-round-1",
    );
    apply_verdict(&db, &first_proposal, &open_head("head-1")).unwrap();
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).unwrap();
    db.answer_operator_question(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_OUT_OF_SCOPE.to_owned())]),
        },
    )
    .unwrap();

    // Round 2 has an ORDINARY (scope_expanding=false) high finding with the exact same file and title.
    let ordinary_same_title = |batch_id: &str, target_sha: &str| {
        format!(
            r#"{{"batch_id":"{batch_id}","verdict":{{"batch_id":"{batch_id}","pr_url":"{}","target_sha":"{target_sha}","phase":"pre_merge","summary":"Ordinary high bug.","revision_warranted":true,"findings":[{{"id":"C1","severity":"high","category":"correctness","confidence":"high","file":"src/store.rs","title":"Stored repechage bouts would duplicate on re-sync","detail":"Real bug in PR code.","sources":["claude-1"],"scope_expanding":false}}],"contradictions":[]}}}}"#,
            super::PR_URL
        )
    };
    let second_proposal = stage_verdict_on(&db, &cycle_root_id, "head-2", ordinary_same_title, "drop-title-round-2");
    let created = apply_verdict(&db, &second_proposal, &open_head("head-2"))
        .unwrap()
        .expect("ordinary high finding must never be suppressed by a dropped scope title");
    let revision = read_task(&db, &created);
    assert!(
        revision
            .description
            .contains("Stored repechage bouts would duplicate on re-sync")
    );
    let verdict = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    assert_eq!(verdict.findings_count, 1);
    assert_eq!(verdict.gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);
}

#[test]
fn followup_routed_finding_is_suppressed_and_reworded_finding_is_not_blindly_dropped() {
    let (_dir, db) = open_db();
    let cycle_root_id = open_review_root(&db);
    let first_proposal = stage_verdict_on(
        &db,
        &cycle_root_id,
        "head-a",
        scoped_only_verdict_payload,
        "followup-round-1",
    );
    apply_verdict(&db, &first_proposal, &open_head("head-a")).unwrap();
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
        &open_head("head-a"),
    )
    .unwrap();

    // Round 2 repeats the same follow-up finding: must be suppressed (no new card).
    let second_proposal = stage_verdict_on(
        &db,
        &cycle_root_id,
        "head-b",
        scoped_only_verdict_payload,
        "followup-round-2",
    );
    apply_verdict(&db, &second_proposal, &open_head("head-b")).unwrap();
    assert!(
        live_scope_decision_id(&db, &cycle_root_id).is_none(),
        "a finding already routed to follow-up must not raise a duplicate card"
    );
    let prior = db.dropped_review_scope_findings(&cycle_root_id).unwrap();
    assert_eq!(prior.len(), 1);
    assert_eq!(prior[0].decision, CHOICE_FOLLOW_UP);
    assert_eq!(prior[0].file.as_deref(), Some("src/store.rs"));

    // Round 3 emits a reworded scope finding: engine does not blindly suppress by
    // loose title matching (rephrasings are prevented via the brief context above).
    let reworded_payload = |batch_id: &str, target_sha: &str| {
        format!(
            r#"{{"batch_id":"{batch_id}","verdict":{{"batch_id":"{batch_id}","pr_url":"{}","target_sha":"{target_sha}","phase":"pre_merge","summary":"Reworded scope finding.","revision_warranted":true,"findings":[{{"id":"C2","severity":"high","category":"correctness","confidence":"high","file":"src/store.rs","title":"Re-sync could duplicate persisted repechage bouts","detail":"Reconcile stored bouts.","sources":["claude-1"],"scope_expanding":true,"scope_reason":"A+C"}}],"contradictions":[]}}}}"#,
            super::PR_URL
        )
    };
    let third_proposal = stage_verdict_on(&db, &cycle_root_id, "head-c", reworded_payload, "followup-round-3");
    apply_verdict(&db, &third_proposal, &open_head("head-c")).unwrap();
    assert!(
        live_scope_decision_id(&db, &cycle_root_id).is_some(),
        "a reworded scope finding has a distinct identity key; brief context handles rephrasings"
    );
}

fn three_scoped_payload(batch_id: &str, target_sha: &str) -> String {
    format!(
        r#"{{"batch_id":"{batch_id}","verdict":{{"batch_id":"{batch_id}","pr_url":"{}","target_sha":"{target_sha}","phase":"pre_merge","summary":"Three scoped findings.","revision_warranted":true,"findings":[{{"id":"C1","severity":"high","category":"correctness","confidence":"high","file":"src/webhook.rs","title":"Add Slack webhook","detail":"Send webhook.","sources":["claude-1"],"scope_expanding":true,"scope_reason":"B"}},{{"id":"C2","severity":"high","category":"correctness","confidence":"high","file":"src/store.rs","title":"Stored repechage bouts would duplicate on re-sync","detail":"Reconcile stored bouts.","sources":["claude-1"],"scope_expanding":true,"scope_reason":"A+C"}},{{"id":"C3","severity":"medium","category":"architecture","confidence":"high","file":"src/big.rs","title":"Refactor adjacent pipeline","detail":"Large rewrite.","sources":["claude-1"],"scope_expanding":true,"scope_reason":"D"}}],"contradictions":[]}}}}"#,
        super::PR_URL
    )
}

#[test]
fn mixed_scope_answer_after_merge_preserves_both_work_sets() {
    let (_dir, db) = open_db();
    let (root, proposal) = stage_verdict(&db, "head-mixed", three_scoped_payload, "closed-mixed");
    apply_verdict(&db, &proposal, &open_head("head-mixed")).unwrap();
    let decision = live_scope_decision_id(&db, &root).unwrap();
    db.answer_operator_question_with(
        &decision,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([
                ("C1".into(), CHOICE_IN_SCOPE.into()),
                ("C2".into(), CHOICE_OUT_OF_SCOPE.into()),
                ("C3".into(), CHOICE_FOLLOW_UP.into()),
            ]),
        },
        &FakePrStateChecker::always(PrOpenState::Merged),
    )
    .unwrap();
    let conn = raw(&db);
    let descriptions: Vec<String> = conn
        .prepare("SELECT description FROM tasks WHERE deleted_at IS NULL AND created_via IN (?1, ?2)")
        .unwrap()
        .query_map(
            params![
                format!("pr_review:scope-accepted:{proposal}"),
                format!("pr_review:scope-followup:{proposal}")
            ],
            |row| row.get(0),
        )
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(descriptions.len(), 2);
    assert!(descriptions.iter().any(|d| d.contains("Add Slack webhook")));
    assert!(descriptions.iter().any(|d| d.contains("Refactor adjacent pipeline")));
    assert_eq!(db.dropped_review_scope_findings(&root).unwrap().len(), 3);
}

#[test]
fn unanswered_scope_finding_keeps_one_card_across_rounds() {
    let (_dir, db) = open_db();
    let (root, first) = stage_verdict(&db, "head-a", scoped_only_verdict_payload, "pending-first");
    apply_verdict(&db, &first, &open_head("head-a")).unwrap();
    let decision = live_scope_decision_id(&db, &root).unwrap();
    let prior = db.dropped_review_scope_findings(&root).unwrap();
    assert_eq!(prior.len(), 1);
    assert_eq!(prior[0].decision, "Awaiting decision");
    let second = stage_verdict_on(&db, &root, "head-b", scoped_only_verdict_payload, "pending-second");
    apply_verdict(&db, &second, &open_head("head-b")).unwrap();
    assert_eq!(live_scope_decision_id(&db, &root).unwrap(), decision);
    assert_eq!(
        db.review_scope_stats(&Default::default()).unwrap().totals.findings_held,
        1
    );
}

fn apply_verdict_superseding_before_commit(
    db: &WorkDb,
    proposal_id: &str,
    head_sha: &str,
) -> anyhow::Result<Option<String>> {
    let inputs = db.review_verdict_comparison(proposal_id)?;
    let observation = crate::work::ReviewVerdictObservation {
        head_observation_generation: db.pr_head_observation_generation(&inputs.cycle_root_id).unwrap(),
        inputs,
        freshness: Some(crate::work::PreMergeTargetFreshness::Current),
        deletions: Some(Vec::new()),
        severity_gate_bar: Default::default(),
    };
    db.test_apply_observed_review_verdict_proposal_before_commit(proposal_id, &open_head(head_sha), observation, || {
        raw(db)
            .execute(
                "UPDATE worker_proposals SET state = 'superseded' WHERE id = ?1",
                params![proposal_id],
            )
            .expect("supersede in-flight proposal before commit");
    })
}

fn scoped_c2_finding() -> boss_pr_review::ConsolidatedFinding {
    serde_json::from_value(serde_json::json!({
        "id": "C2",
        "severity": "high",
        "category": "correctness",
        "confidence": "high",
        "file": "src/store.rs",
        "title": "Stored repechage bouts would duplicate on re-sync",
        "detail": "Reconcile stored bouts.",
        "sources": ["claude-1"],
        "scope_expanding": true,
        "scope_reason": "A+C"
    }))
    .unwrap()
}

#[test]
fn retried_verdict_does_not_suppress_its_own_pending_scope_findings() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-retry", scoped_only_verdict_payload, "retry-own-scope");
    let root = read_task(&db, &root_id);

    // Simulate a prior apply pass that raised the scope decision and then failed
    // before `commit_applied_review_verdict` landed.
    let prior_decision = db
        .test_raise_review_scope_gate_decision(&root, &root_id, &proposal_id, 42, super::PR_URL, &[scoped_c2_finding()])
        .unwrap();

    // Retrying the same still-proposed verdict must not suppress its own rows.
    let created = apply_verdict(&db, &proposal_id, &open_head("head-retry")).unwrap();
    assert!(
        created.is_none(),
        "scoped-only verdict still mints no automatic revision"
    );

    let live_decisions: Vec<String> = raw(&db)
        .prepare("SELECT id FROM tasks WHERE created_via LIKE ?1 AND deleted_at IS NULL")
        .unwrap()
        .query_map(params![format!("{CREATED_VIA_PREFIX}{root_id}:%")], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(live_decisions, vec![prior_decision.id]);

    let verdict = db
        .latest_review_verdict(&root_id)
        .unwrap()
        .expect("retried apply must commit the verdict");
    assert_eq!(verdict.findings_count, 1);
    assert_eq!(verdict.gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);
    let stats = db.review_scope_stats(&Default::default()).unwrap();
    assert_eq!(stats.totals.decisions_raised, 1);
    assert_eq!(stats.totals.findings_held, 1);
    assert_eq!(stats.totals.by_answer.unanswered, 1);
}

#[test]
fn superseded_verdict_through_apply_path_tombstones_scope_decision_and_replacement_counts_once() {
    let (_dir, db) = open_db();
    let (root_id, first_proposal) = stage_verdict(&db, "head-sup", mixed_verdict_payload, "superseded-direct");

    // Supersede the proposal during the real apply path (after the scope decision
    // is materialized and committed, right before `commit_applied_review_verdict`).
    let applied = apply_verdict_superseding_before_commit(&db, &first_proposal, "head-sup").unwrap();
    assert!(applied.is_none());

    // The scope decision raised for the superseded proposal must be tombstoned,
    // and its rows must be gone from stats and suppression/brief context.
    assert!(live_scope_decision_id(&db, &root_id).is_none());
    let tombstoned_count: i64 = raw(&db)
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via = ?1 AND deleted_at IS NOT NULL",
            params![format!("{CREATED_VIA_PREFIX}{root_id}:{first_proposal}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tombstoned_count, 1);
    let stats_after_supersede = db.review_scope_stats(&Default::default()).unwrap();
    assert_eq!(stats_after_supersede.totals.decisions_raised, 0);
    assert_eq!(stats_after_supersede.totals.findings_held, 0);
    assert!(db.dropped_review_scope_findings(&root_id).unwrap().is_empty());

    // Applying a replacement verdict raises a fresh decision and counts it once.
    let replacement = stage_verdict_on(&db, &root_id, "head-sup-2", scoped_only_verdict_payload, "replacement");
    apply_verdict(&db, &replacement, &open_head("head-sup-2")).unwrap();
    let replacement_decision = live_scope_decision_id(&db, &root_id).expect("replacement must raise a decision");
    assert_eq!(read_task(&db, &replacement_decision).status, TaskStatus::Blocked);
    let stats_after_replacement = db.review_scope_stats(&Default::default()).unwrap();
    assert_eq!(stats_after_replacement.totals.decisions_raised, 1);
    assert_eq!(stats_after_replacement.totals.findings_held, 1);
    assert_eq!(stats_after_replacement.totals.by_answer.unanswered, 1);
}

#[test]
fn superseded_retry_tombstones_previously_raised_scope_decision_and_removes_rows() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-sup-retry", mixed_verdict_payload, "superseded-retry");
    let root = read_task(&db, &root_id);

    // Pre-materialize the scope decision as if an earlier attempt crashed before
    // bookkeeping commit.
    let prior_decision = db
        .test_raise_review_scope_gate_decision(&root, &root_id, &proposal_id, 42, super::PR_URL, &[scoped_c2_finding()])
        .unwrap();
    assert_eq!(
        db.review_scope_stats(&Default::default()).unwrap().totals.findings_held,
        1
    );

    // Retry the apply while the proposal is superseded before bookkeeping commit.
    let applied = apply_verdict_superseding_before_commit(&db, &proposal_id, "head-sup-retry").unwrap();
    assert!(applied.is_none());

    // The retry must carry `prior_decision` through `extra_orphan_ids` and
    // tombstone it + delete its `pr_review_scope_decisions` rows.
    assert!(live_scope_decision_id(&db, &root_id).is_none());
    let deleted_at: Option<String> = raw(&db)
        .query_row(
            "SELECT deleted_at FROM tasks WHERE id = ?1",
            params![prior_decision.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(deleted_at.is_some(), "prior scope decision must be tombstoned");
    let stats = db.review_scope_stats(&Default::default()).unwrap();
    assert_eq!(stats.totals.decisions_raised, 0);
    assert_eq!(stats.totals.findings_held, 0);
    assert!(db.dropped_review_scope_findings(&root_id).unwrap().is_empty());
}

#[test]
fn list_operator_questions_resolves_by_question_id() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-oq", scoped_only_verdict_payload, "list-by-oq-id");
    apply_verdict(&db, &proposal_id, &open_head("head-oq")).unwrap();
    let decision_id = live_scope_decision_id(&db, &root_id).unwrap();
    let by_task = db.list_operator_questions(&decision_id).unwrap();
    assert_eq!(by_task.len(), 1);
    let question_id = &by_task[0].question.id;
    assert!(question_id.starts_with("oq_"));
    let by_question_id = db.list_operator_questions(question_id).unwrap();
    assert_eq!(by_question_id.len(), 1);
    assert_eq!(by_question_id[0].question.id, *question_id);
}

#[test]
fn stale_head_retry_tombstones_scope_decision_raised_by_failed_prior_pass() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-old", scoped_only_verdict_payload, "stale-retry");
    let root = read_task(&db, &root_id);

    // A prior pass raised the decision and failed before its bookkeeping
    // commit; then the PR head moved before the retry.
    let prior_decision = db
        .test_raise_review_scope_gate_decision(&root, &root_id, &proposal_id, 42, super::PR_URL, &[scoped_c2_finding()])
        .unwrap();
    assert_eq!(
        db.review_scope_stats(&Default::default()).unwrap().totals.findings_held,
        1
    );

    let created = apply_verdict(&db, &proposal_id, &open_head("head-new")).unwrap();
    assert!(created.is_none());

    assert!(live_scope_decision_id(&db, &root_id).is_none());
    let deleted_at: Option<String> = raw(&db)
        .query_row(
            "SELECT deleted_at FROM tasks WHERE id = ?1",
            params![prior_decision.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        deleted_at.is_some(),
        "stale-head retry must tombstone the parked decision"
    );
    let stats = db.review_scope_stats(&Default::default()).unwrap();
    assert_eq!(stats.totals.decisions_raised, 0);
    assert_eq!(stats.totals.findings_held, 0);
}

#[test]
fn delta_rereview_prior_round_omits_scope_expanding_findings() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-r1", mixed_verdict_payload, "delta-prior-mixed");
    apply_verdict(&db, &proposal_id, &open_head("head-r1")).unwrap();

    let round = db
        .latest_prior_pre_merge_review_round(&root_id, super::PR_URL, None)
        .unwrap()
        .expect("round 1 recorded an informative verdict");
    let ids: Vec<_> = round.findings.iter().filter_map(|f| f.id.as_deref()).collect();
    assert_eq!(
        ids,
        vec!["C1"],
        "the held scope finding must not be carried into the delta brief"
    );
}

#[test]
fn delta_rereview_prior_round_after_scoped_only_round_carries_no_findings_or_summary() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-r1", scoped_only_verdict_payload, "delta-prior-scoped");
    apply_verdict(&db, &proposal_id, &open_head("head-r1")).unwrap();

    let round = db
        .latest_prior_pre_merge_review_round(&root_id, super::PR_URL, None)
        .unwrap()
        .expect("round 1 recorded an informative verdict");
    assert!(round.findings.is_empty());
    assert!(
        round.summary.is_none(),
        "the prior summary narrates the held finding and must not reach the delta brief"
    );
}

#[test]
fn delta_round_two_reemitting_held_finding_mints_no_revision_and_keeps_one_decision() {
    let (_dir, db) = open_db();
    let (root_id, round1) = stage_verdict(&db, "head-r1", scoped_only_verdict_payload, "delta-r1");
    assert!(apply_verdict(&db, &round1, &open_head("head-r1")).unwrap().is_none());
    let decision = live_scope_decision_id(&db, &root_id).expect("round 1 raises the decision");

    let round2 = stage_verdict_on(&db, &root_id, "head-r2", scoped_only_verdict_payload, "delta-r2");
    let created = apply_verdict(&db, &round2, &open_head("head-r2")).unwrap();
    assert!(created.is_none(), "a re-emitted held finding must not mint a revision");

    assert_eq!(
        live_scope_decision_id(&db, &root_id).as_deref(),
        Some(decision.as_str())
    );
    assert_eq!(read_task(&db, &decision).status, TaskStatus::Blocked);
    let live_decisions: i64 = raw(&db)
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via LIKE ?1 AND deleted_at IS NULL",
            params![format!("{CREATED_VIA_PREFIX}{root_id}:%")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(live_decisions, 1, "no second decision chore may be raised");
    let stats = db.review_scope_stats(&Default::default()).unwrap();
    assert_eq!(stats.totals.findings_held, 1);
}

fn seven_finding_scoped_high_and_six_ordinary_medium_payload(batch_id: &str, target_sha: &str) -> String {
    serde_json::json!({
        "batch_id": batch_id,
        "verdict": {
            "batch_id": batch_id,
            "pr_url": super::PR_URL,
            "target_sha": target_sha,
            "phase": "pre_merge",
            "summary": "One scope-expanding high finding and six in-scope medium findings.",
            "revision_warranted": true,
            "findings": [
                {
                    "id": "C1",
                    "severity": "high",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/experiments.rs",
                    "title": "Backfill historical experiment assignments across stored products",
                    "detail": "Requires migrating stored data across products.",
                    "sources": ["claude-1"],
                    "scope_expanding": true,
                    "scope_reason": "A"
                },
                {
                    "id": "C2",
                    "severity": "medium",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/arms.rs",
                    "title": "Arm bucket hash skips driver normalization",
                    "detail": "Normalize driver slug before hashing.",
                    "sources": ["claude-1"]
                },
                {
                    "id": "C3",
                    "severity": "medium",
                    "category": "edgecase",
                    "confidence": "high",
                    "file": "src/arms.rs",
                    "title": "Empty product id falls back to control arm",
                    "detail": "Reject empty product ids before assignment.",
                    "sources": ["claude-1"]
                },
                {
                    "id": "C4",
                    "severity": "medium",
                    "category": "tests",
                    "confidence": "high",
                    "file": "src/arms_tests.rs",
                    "title": "Balance test omits multi-product distribution check",
                    "detail": "Cover two products across all drivers.",
                    "sources": ["claude-1"]
                },
                {
                    "id": "C5",
                    "severity": "medium",
                    "category": "architecture",
                    "confidence": "medium",
                    "file": "src/eligibility.rs",
                    "title": "Eligibility check runs after arm lookup",
                    "detail": "Check eligibility before reading or assigning an arm.",
                    "sources": ["claude-1"]
                },
                {
                    "id": "C6",
                    "severity": "medium",
                    "category": "readability",
                    "confidence": "high",
                    "file": "src/report.rs",
                    "title": "Imbalance ratio label swaps numerator and denominator",
                    "detail": "Align label with computed treatment/control ratio.",
                    "sources": ["claude-1"]
                },
                {
                    "id": "C7",
                    "severity": "low",
                    "category": "tests",
                    "confidence": "medium",
                    "file": "src/report_tests.rs",
                    "title": "Zero-arm product edge case lacks assertion",
                    "detail": "Assert empty arm table renders N/A.",
                    "sources": ["claude-1"]
                }
            ],
            "contradictions": [
                {
                    "file": "src/eligibility.rs",
                    "description": "Whether arm assignment runs on ineligible tasks",
                    "positions": [
                        { "role": "claude", "claim": "Runs before eligibility check" }
                    ],
                    "resolution": "Confirmed in src/eligibility.rs that lookup precedes the guard.",
                    "resolved_in_favor_of": "claude"
                }
            ]
        }
    })
    .to_string()
}

#[test]
fn warranted_verdict_with_scope_decision_on_one_finding_mints_revision_for_remaining_findings() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(
        &db,
        "be8675a",
        seven_finding_scoped_high_and_six_ordinary_medium_payload,
        "warranted-plus-scope-c1",
    );
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = 'be8675a' WHERE id = ?1",
            params![root_id],
        )
        .unwrap();

    let applied = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &proposal_id,
        &open_head("be8675a"),
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    let revision_id = applied
        .remediation_id
        .expect("warranted verdict must mint a findings revision for C2-C7");
    let revision = read_task(&db, &revision_id);
    assert_eq!(revision.kind, TaskKind::Revision);
    assert!(
        !revision
            .description
            .contains("Backfill historical experiment assignments"),
        "scope-expanding C1 must be excluded from the automatic revision: {}",
        revision.description
    );
    for expected in [
        "Arm bucket hash skips driver normalization",
        "Empty product id falls back to control arm",
        "Balance test omits multi-product distribution check",
        "Eligibility check runs after arm lookup",
        "Imbalance ratio label swaps numerator and denominator",
        "Zero-arm product edge case lacks assertion",
    ] {
        assert!(
            revision.description.contains(expected),
            "missing in-scope finding `{expected}` in revision description: {}",
            revision.description
        );
    }

    let decision_id = live_scope_decision_id(&db, &root_id).expect("C1 must raise a scope decision");
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C1".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
        &open_head("be8675a"),
    )
    .unwrap();

    let verdict = db.latest_review_verdict(&root_id).unwrap().unwrap();
    assert!(verdict.revision_warranted);
    assert_eq!(verdict.revision_task_id.as_deref(), Some(revision_id.as_str()));
    assert_eq!(verdict.revision_skip_reason, None);

    let runtime = db.get_task_runtime(&root_id).unwrap();
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("revision_pending"));
    assert!(
        !runtime
            .dispatch_wait_label
            .as_deref()
            .unwrap_or_default()
            .contains("human review decision"),
        "wait label must never claim a human decision is pending: {:?}",
        runtime.dispatch_wait_label
    );
}

#[test]
fn stuck_warranted_verdict_after_scope_decision_recovers_missing_revision_on_next_evaluation() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(
        &db,
        "be8675a",
        seven_finding_scoped_high_and_six_ordinary_medium_payload,
        "stuck-after-scope-c1",
    );
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = 'be8675a' WHERE id = ?1",
            params![root_id],
        )
        .unwrap();

    // Apply and answer C1 as separate work, then remove the minted revision and
    // clear revision_task_id to construct a stranded warranted verdict with no
    // linked revision and no skip reason.
    let applied = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &proposal_id,
        &open_head("be8675a"),
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    let initial_revision_id = applied.remediation_id.unwrap();
    let decision_id = live_scope_decision_id(&db, &root_id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C1".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
        &open_head("be8675a"),
    )
    .unwrap();
    {
        let conn = raw(&db);
        conn.execute(
            "DELETE FROM work_executions WHERE work_item_id = ?1",
            params![initial_revision_id],
        )
        .unwrap();
        conn.execute("DELETE FROM tasks WHERE id = ?1", params![initial_revision_id])
            .unwrap();
        conn.execute(
            "UPDATE pr_review_verdicts SET revision_task_id = NULL, revision_skip_reason = NULL WHERE proposal_id = ?1",
            params![proposal_id],
        )
        .unwrap();
    }

    // No open questions, no revisions: card wait text must reflect awaiting revision creation,
    // never "waiting for a human review decision".
    let before_eval_runtime = db.get_task_runtime(&root_id).unwrap();
    assert_eq!(
        before_eval_runtime.dispatch_wait_reason.as_deref(),
        Some("revision_pending")
    );
    assert_eq!(
        before_eval_runtime.dispatch_wait_label.as_deref(),
        Some("waiting for its findings revision to be created")
    );

    // Next evaluation pass recovers the stuck item and mints the C2-C7 revision.
    let stats = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &open_head("be8675a"),
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    assert_eq!(stats.created_work, 1);

    let verdict = db.latest_review_verdict(&root_id).unwrap().unwrap();
    let recovered_revision_id = verdict
        .revision_task_id
        .expect("recovery pass must mint and link the missing revision");
    assert_eq!(verdict.revision_skip_reason, None);
    let recovered = read_task(&db, &recovered_revision_id);
    assert_eq!(recovered.kind, TaskKind::Revision);
    assert!(
        !recovered
            .description
            .contains("Backfill historical experiment assignments"),
        "resolved scope finding C1 must remain excluded: {}",
        recovered.description
    );
    assert!(
        recovered
            .description
            .contains("Arm bucket hash skips driver normalization"),
        "{}",
        recovered.description
    );

    let after_eval_runtime = db.get_task_runtime(&root_id).unwrap();
    assert_eq!(
        after_eval_runtime.dispatch_wait_reason.as_deref(),
        Some("revision_pending")
    );
    let label = after_eval_runtime
        .dispatch_wait_label
        .as_deref()
        .expect("revision_pending wait must carry a label");
    assert!(
        label.contains("PR #42 review: 6 finding(s)") && !label.contains("human"),
        "expected label pointing at the recovered 6-finding revision, got: {label}"
    );

    // Second pass is a no-op and the unmaterialized partial index is empty.
    assert!(db.list_unmaterialized_warranted_review_verdicts().unwrap().is_empty());
    let second = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &open_head("be8675a"),
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    assert_eq!(second.created_work, 0);
}

#[test]
fn scoped_only_verdict_records_skip_reason_and_clears_human_decision_wait_once_answered() {
    let (_dir, db) = open_db();
    let (root_id, proposal_id) = stage_verdict(&db, "head-scoped", scoped_only_verdict_payload, "scoped-skip-wait");
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head-scoped' WHERE id = ?1",
            params![root_id],
        )
        .unwrap();

    assert!(
        apply_verdict(&db, &proposal_id, &open_head("head-scoped"))
            .unwrap()
            .is_none()
    );

    let verdict_while_open = db.latest_review_verdict(&root_id).unwrap().unwrap();
    assert!(verdict_while_open.revision_warranted);
    assert_eq!(verdict_while_open.revision_task_id, None);
    assert_eq!(
        verdict_while_open.revision_skip_reason.as_deref(),
        Some(crate::work::REVISION_SKIP_HELD_FOR_SCOPE_DECISION)
    );
    let runtime_while_open = db.get_task_runtime(&root_id).unwrap();
    assert_eq!(
        runtime_while_open.dispatch_wait_label.as_deref(),
        Some("waiting for a human review decision"),
        "while the scope operator question is open, waiting for a human review decision is truthful"
    );

    let decision_id = live_scope_decision_id(&db, &root_id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
        &open_head("head-scoped"),
    )
    .unwrap();

    let verdict_after = db.latest_review_verdict(&root_id).unwrap().unwrap();
    assert_eq!(verdict_after.gate_outcome, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);
    assert_eq!(
        verdict_after.revision_skip_reason.as_deref(),
        Some(crate::work::REVISION_SKIP_RESOLVED_BY_SCOPE_DECISION)
    );
    let runtime_after = db.get_task_runtime(&root_id).unwrap();
    assert_eq!(runtime_after.dispatch_wait_reason.as_deref(), Some("review_complete"));
    assert_eq!(
        runtime_after.dispatch_wait_label.as_deref(),
        Some("review complete; waiting for checks and merge handling")
    );
}

struct CheckFailingPrStateChecker {
    head_sha: Option<String>,
    message: &'static str,
}

impl crate::work::PrStateChecker for CheckFailingPrStateChecker {
    fn base_verdict(&self, _pr_url: &str) -> anyhow::Result<crate::work::PrBaseVerdict> {
        Ok(crate::work::PrBaseVerdict::NotChecked)
    }

    fn check(&self, _pr_url: &str) -> anyhow::Result<PrOpenState> {
        anyhow::bail!("{}", self.message)
    }

    fn inspect(&self, _pr_url: &str) -> anyhow::Result<crate::work::PrInspect> {
        Ok(crate::work::PrInspect {
            open_state: PrOpenState::Open,
            head_sha: self.head_sha.clone(),
            head_ref_name: None,
        })
    }
}

#[test]
fn in_scope_answer_on_unmaterialized_mixed_verdict_mints_two_non_overlapping_revisions() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-mixed", mixed_verdict_payload, "mixed-in-scope");
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head-mixed' WHERE id = ?1",
            params![cycle_root_id],
        )
        .unwrap();
    let initial_revision_id = apply_verdict(&db, &proposal_id, &open_head("head-mixed"))
        .unwrap()
        .expect("mixed verdict mints ordinary findings revision");
    // Construct a stranded mixed verdict with no linked revision and no skip reason.
    {
        let conn = raw(&db);
        conn.execute(
            "DELETE FROM work_executions WHERE work_item_id = ?1",
            params![initial_revision_id],
        )
        .unwrap();
        conn.execute("DELETE FROM tasks WHERE id = ?1", params![initial_revision_id])
            .unwrap();
        conn.execute(
            "UPDATE pr_review_verdicts SET revision_task_id = NULL, revision_skip_reason = NULL WHERE proposal_id = ?1",
            params![proposal_id],
        )
        .unwrap();
    }

    let decision_id = live_scope_decision_id(&db, &cycle_root_id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_IN_SCOPE.to_owned())]),
        },
        &open_head("head-mixed"),
    )
    .unwrap();

    let conn = raw(&db);
    let mut stmt = conn
        .prepare("SELECT id, created_via FROM tasks WHERE kind = 'revision' AND deleted_at IS NULL ORDER BY id ASC")
        .unwrap();
    let rows: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    drop(stmt);
    drop(conn);
    assert_eq!(
        rows.len(),
        2,
        "expected one accepted-scope revision and one ordinary-findings revision, got: {rows:?}"
    );
    let accepted = rows
        .iter()
        .find(|(_, via)| via.starts_with(crate::work::CREATED_VIA_ACCEPTED_PREFIX))
        .expect("accepted-scope revision must exist");
    let ordinary = rows
        .iter()
        .find(|(_, via)| via == &format!("pr_review:{proposal_id}"))
        .expect("ordinary-findings revision must exist");
    let accepted_task = read_task(&db, &accepted.0);
    let ordinary_task = read_task(&db, &ordinary.0);
    assert!(
        accepted_task
            .description
            .contains("Stored repechage bouts would duplicate on re-sync")
    );
    assert!(!accepted_task.description.contains("Unchecked index"));
    assert!(ordinary_task.description.contains("Unchecked index"));
    assert!(
        !ordinary_task
            .description
            .contains("Stored repechage bouts would duplicate on re-sync")
    );
}

#[test]
fn failed_pr_check_during_scope_answer_defers_to_recovery_instead_of_marking_resolved() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-defer", mixed_verdict_payload, "mixed-defer-answer");
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head-defer' WHERE id = ?1",
            params![cycle_root_id],
        )
        .unwrap();
    let initial_revision_id = apply_verdict(&db, &proposal_id, &open_head("head-defer"))
        .unwrap()
        .unwrap();
    {
        let conn = raw(&db);
        conn.execute(
            "DELETE FROM work_executions WHERE work_item_id = ?1",
            params![initial_revision_id],
        )
        .unwrap();
        conn.execute("DELETE FROM tasks WHERE id = ?1", params![initial_revision_id])
            .unwrap();
        conn.execute(
            "UPDATE pr_review_verdicts SET revision_task_id = NULL, revision_skip_reason = NULL WHERE proposal_id = ?1",
            params![proposal_id],
        )
        .unwrap();
    }

    let failing_checker = CheckFailingPrStateChecker {
        head_sha: Some("head-defer".to_owned()),
        message: "gh pr view transient timeout",
    };
    let decision_id = live_scope_decision_id(&db, &cycle_root_id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C2".to_owned(), CHOICE_FOLLOW_UP.to_owned())]),
        },
        &failing_checker,
    )
    .unwrap();

    let verdict_after_fail = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    assert_eq!(verdict_after_fail.revision_task_id, None);
    let reason = verdict_after_fail
        .revision_skip_reason
        .as_deref()
        .expect("deferred recovery reason must be recorded on the verdict");
    assert!(
        reason.starts_with(crate::work::REVISION_SKIP_DEFERRED_PREFIX),
        "expected retryable deferred reason, got: {reason}"
    );
    assert!(reason.contains("gh pr view transient timeout"), "{reason}");
    assert_ne!(reason, crate::work::REVISION_SKIP_RESOLVED_BY_SCOPE_DECISION);

    let runtime_after_fail = db.get_task_runtime(&cycle_root_id).unwrap();
    assert_ne!(
        runtime_after_fail.dispatch_wait_reason.as_deref(),
        Some("review_complete"),
        "deferred ordinary findings must never appear review_complete"
    );
    assert_eq!(
        runtime_after_fail.dispatch_wait_reason.as_deref(),
        Some("revision_pending")
    );
    assert_eq!(db.list_unmaterialized_warranted_review_verdicts().unwrap().len(), 1);

    let stats = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &open_head("head-defer"),
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    assert_eq!(stats.created_work, 1);
    let recovered = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    let revision_id = recovered
        .revision_task_id
        .expect("recovery sweep must mint and link the ordinary findings revision");
    assert_eq!(recovered.revision_skip_reason, None);
    let revision = read_task(&db, &revision_id);
    assert!(revision.description.contains("Unchecked index"));
}

#[test]
fn recovery_records_deferral_reason_on_unknown_head_and_pr_check_error_then_recovers() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "head-rec", ordinary_verdict_payload, "rec-defer-reasons");
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head-rec' WHERE id = ?1",
            params![cycle_root_id],
        )
        .unwrap();
    let initial_revision_id = apply_verdict(&db, &proposal_id, &open_head("head-rec"))
        .unwrap()
        .unwrap();
    {
        let conn = raw(&db);
        conn.execute(
            "DELETE FROM work_executions WHERE work_item_id = ?1",
            params![initial_revision_id],
        )
        .unwrap();
        conn.execute("DELETE FROM tasks WHERE id = ?1", params![initial_revision_id])
            .unwrap();
        conn.execute(
            "UPDATE pr_review_verdicts SET revision_task_id = NULL, revision_skip_reason = NULL WHERE proposal_id = ?1",
            params![proposal_id],
        )
        .unwrap();
    }

    // 1. Unknown live PR head records a retryable deferral reason.
    let unknown_head_checker = FakePrStateChecker::always(PrOpenState::Open);
    let stats_unknown = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &unknown_head_checker,
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    assert_eq!(stats_unknown.created_work, 0);
    let after_unknown = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    assert_eq!(after_unknown.revision_task_id, None);
    assert!(
        after_unknown
            .revision_skip_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(crate::work::REVISION_SKIP_DEFERRED_PREFIX) && r.contains("unknown")),
        "expected deferred unknown-head reason, got: {:?}",
        after_unknown.revision_skip_reason
    );
    assert_eq!(db.list_unmaterialized_warranted_review_verdicts().unwrap().len(), 1);

    // 2. Failing PR check during materialization updates the deferral reason and stays retryable.
    let failing_checker = CheckFailingPrStateChecker {
        head_sha: Some("head-rec".to_owned()),
        message: "github 502 bad gateway",
    };
    let stats_fail = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &failing_checker,
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    assert_eq!(stats_fail.failed, 1);
    assert_eq!(stats_fail.created_work, 0);
    let after_fail = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    assert_eq!(after_fail.revision_task_id, None);
    assert!(
        after_fail.revision_skip_reason.as_deref().is_some_and(|r| r
            .starts_with(crate::work::REVISION_SKIP_DEFERRED_PREFIX)
            && r.contains("github 502 bad gateway")),
        "expected deferred error reason, got: {:?}",
        after_fail.revision_skip_reason
    );
    assert_eq!(db.list_unmaterialized_warranted_review_verdicts().unwrap().len(), 1);

    // 3. Subsequent sweep with a healthy checker recovers the revision and clears the reason.
    let stats_ok = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &open_head("head-rec"),
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    assert_eq!(stats_ok.created_work, 1);
    let recovered = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    assert!(recovered.revision_task_id.is_some());
    assert_eq!(recovered.revision_skip_reason, None);
    assert!(db.list_unmaterialized_warranted_review_verdicts().unwrap().is_empty());
}

#[test]
fn post_merge_high_bar_scope_answer_does_not_materialize_below_bar_ordinary_findings() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let cycle_root = create_test_chore_manual(&db, product.id, "merged review target");
    bind_open_pr(&db, &cycle_root.id);
    let reviewer = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(cycle_root.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let mut post_merge_input = batch_input(cycle_root.id.clone(), "merge-sha-1", ReviewBatchPhase::PostMerge);
    post_merge_input.merge_sha = Some("merge-sha-1".to_owned());
    let (batch, _) = db
        .create_review_batch(
            post_merge_input,
            &[member(
                ReviewBatchMemberRole::PostMergeReviewer,
                Some(reviewer.id.clone()),
                ReviewBatchMemberStatus::Pending,
            )],
        )
        .unwrap();
    let payload = format!(
        r#"{{"batch_id":"{}","verdict":{{"batch_id":"{}","pr_url":"{}","target_sha":"merge-sha-1","phase":"post_merge","summary":"One high scope finding and one medium ordinary finding.","revision_warranted":true,"findings":[{{"id":"C1","severity":"high","category":"correctness","confidence":"high","file":"src/store.rs","title":"Backfill historical rows","detail":"Needs backfill.","sources":["claude"],"scope_expanding":true,"scope_reason":"A"}},{{"id":"C2","severity":"medium","category":"correctness","confidence":"high","file":"src/lib.rs","title":"Minor naming mismatch","detail":"Below post-merge high bar.","sources":["claude"]}}],"contradictions":[]}}}}"#,
        batch.id,
        batch.id,
        super::PR_URL
    );
    let proposal_id = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &reviewer.id,
            work_item_id: &cycle_root.id,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &payload,
            idempotency_key: "post-merge-high-bar-verdict",
        })
        .unwrap()
        .unwrap()
        .proposal
        .id;

    // Apply under the post-merge HighOrAbove bar: C2 (medium) is stripped,
    // C1 (high, scope-expanding) raises a scope decision, no follow-up minted.
    assert!(db.review_verdict_batch_applying(&proposal_id).unwrap());
    let inputs = db.review_verdict_comparison(&proposal_id).unwrap();
    let applied = db
        .apply_observed_review_verdict_proposal_reporting_with_options(
            &proposal_id,
            &FakePrStateChecker::always(PrOpenState::Merged),
            crate::work::ReviewVerdictObservation {
                inputs,
                head_observation_generation: 0,
                freshness: None,
                deletions: Some(Vec::new()),
                severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar::HighOrAbove,
            },
            crate::work::ReviewVerdictApplyOptions::default(),
        )
        .unwrap();
    assert!(applied.changed_pr.is_some(), "post-merge verdict must apply");
    assert_eq!(applied.remediation_id, None);
    let verdict_before = db.latest_review_verdict(&cycle_root.id).unwrap().unwrap();
    assert_eq!(
        verdict_before.revision_skip_reason.as_deref(),
        Some(crate::work::REVISION_SKIP_HELD_FOR_SCOPE_DECISION)
    );

    // Answer C1 as out-of-scope (dropped). The medium ordinary finding C2 must
    // NOT be materialized as a post-merge follow-up.
    let decision_id = live_scope_decision_id(&db, &cycle_root.id).unwrap();
    db.answer_operator_question_with(
        &decision_id,
        OperatorAnswer::PerItemChoice {
            choices: std::collections::BTreeMap::from([("C1".to_owned(), CHOICE_OUT_OF_SCOPE.to_owned())]),
        },
        &FakePrStateChecker::always(PrOpenState::Merged),
    )
    .unwrap();

    let post_merge_followups: i64 = raw(&db)
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via = ?1 AND deleted_at IS NULL",
            params![format!("pr_review:post_merge:{proposal_id}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        post_merge_followups, 0,
        "scope answer must not bypass the post-merge HighOrAbove bar for medium ordinary findings"
    );
    let verdict_after = db.latest_review_verdict(&cycle_root.id).unwrap().unwrap();
    assert_eq!(verdict_after.revision_task_id, None);
    assert_eq!(
        verdict_after.revision_skip_reason.as_deref(),
        Some(crate::work::REVISION_SKIP_RESOLVED_BY_SCOPE_DECISION)
    );
}

#[test]
fn recovery_marks_older_verdict_superseded_by_newer_informative_verdict_on_same_head() {
    let (_dir, db) = open_db();
    let (cycle_root_id, proposal_id) = stage_verdict(&db, "same-head", ordinary_verdict_payload, "older-same-head");
    raw(&db)
        .execute(
            "UPDATE tasks SET pr_head_sha = 'same-head' WHERE id = ?1",
            params![cycle_root_id],
        )
        .unwrap();
    let initial_revision_id = apply_verdict(&db, &proposal_id, &open_head("same-head"))
        .unwrap()
        .unwrap();
    {
        let conn = raw(&db);
        conn.execute(
            "DELETE FROM work_executions WHERE work_item_id = ?1",
            params![initial_revision_id],
        )
        .unwrap();
        conn.execute("DELETE FROM tasks WHERE id = ?1", params![initial_revision_id])
            .unwrap();
        conn.execute(
            "UPDATE pr_review_verdicts
             SET revision_task_id = NULL, revision_skip_reason = NULL, created_at = '1'
             WHERE proposal_id = ?1",
            params![proposal_id],
        )
        .unwrap();
    }

    // Record a newer informative verdict (e.g. an explicit re-review) on the exact same SHA.
    let newer_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(cycle_root_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    {
        let conn = raw(&db);
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &newer_exec.id,
            &cycle_root_id,
            &crate::work::ReviewVerdictInput {
                head_sha: Some("same-head".to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }

    let stats = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &open_head("same-head"),
        &|_| Vec::new(),
        &crate::review_verdict_apply_sweep::ReviewVerdictExperiments::default(),
    )
    .unwrap();
    assert_eq!(stats.created_work, 0);
    let older_skip: Option<String> = raw(&db)
        .query_row(
            "SELECT revision_skip_reason FROM pr_review_verdicts WHERE proposal_id = ?1",
            params![proposal_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(older_skip.as_deref(), Some("superseded by a later review round"));
    assert!(db.list_unmaterialized_warranted_review_verdicts().unwrap().is_empty());
}

#[test]
fn review_verdict_findings_recovery_kill_switch_disables_recovery_and_wider_minting() {
    let (dir, db) = open_db();
    let flags = std::sync::Arc::new(boss_feature_flags::FeatureFlagsStore::new(
        dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::REVIEW_VERDICT_FINDINGS_RECOVERY_FLAG, false)
        .unwrap();
    let experiments = crate::review_verdict_apply_sweep::ReviewVerdictExperiments::new(flags.clone());

    // 1. With the kill switch off, a warranted verdict whose high finding is
    // scope-expanding and whose remaining ordinary finding is low (below the
    // pre-merge MediumOrAbove bar) does NOT mint an automatic revision,
    // restoring the previous `ordinary_revision_warranted` condition.
    let (cycle_root_id, proposal_id) = stage_verdict(
        &db,
        "head-ks",
        |batch_id, target_sha| {
            serde_json::json!({
                "batch_id": batch_id,
                "verdict": {
                    "batch_id": batch_id,
                    "pr_url": super::PR_URL,
                    "target_sha": target_sha,
                    "phase": "pre_merge",
                    "summary": "Mixed findings",
                    "revision_warranted": true,
                    "findings": [
                        {
                            "id": "C1",
                            "severity": "high",
                            "category": "correctness",
                            "file": "src/lib.rs",
                            "title": "Out-of-scope redesign",
                            "detail": "Redesign another subsystem",
                            "sources": ["claude-1"],
                            "confidence": "high",
                            "scope_expanding": true,
                            "scope_reason": "A"
                        },
                        {
                            "id": "C2",
                            "severity": "low",
                            "category": "readability",
                            "file": "src/lib.rs",
                            "title": "Minor naming nit",
                            "detail": "Rename local variable",
                            "sources": ["claude-1"],
                            "confidence": "high"
                        }
                    ],
                    "contradictions": []
                }
            })
            .to_string()
        },
        "kill-switch-minting",
    );
    let applied = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &proposal_id,
        &open_head("head-ks"),
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap();
    assert_eq!(
        applied.remediation_id, None,
        "kill switch off must not mint a revision when only a below-bar ordinary finding remains"
    );

    // 2. With the kill switch off, the periodic sweep skips the recovery loop
    // for unmaterialized warranted verdicts.
    raw(&db)
        .execute(
            "UPDATE pr_review_verdicts SET revision_task_id = NULL, revision_skip_reason = NULL WHERE proposal_id = ?1",
            params![proposal_id],
        )
        .unwrap();
    assert_eq!(db.list_unmaterialized_warranted_review_verdicts().unwrap().len(), 1);
    let stats_off = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &open_head("head-ks"),
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap();
    assert_eq!(stats_off.created_work, 0);
    assert_eq!(stats_off.applied, 0);
    assert_eq!(
        db.list_unmaterialized_warranted_review_verdicts().unwrap().len(),
        1,
        "kill switch off must leave unmaterialized verdicts untouched"
    );

    // 3. Re-enabling the kill switch allows the recovery sweep to materialize it.
    flags
        .set(boss_feature_flags::REVIEW_VERDICT_FINDINGS_RECOVERY_FLAG, true)
        .unwrap();
    let stats_on = crate::review_verdict_apply_sweep::apply_pending_review_verdicts_with(
        &db,
        &open_head("head-ks"),
        &|_| Vec::new(),
        &experiments,
    )
    .unwrap();
    assert_eq!(stats_on.created_work, 1);
    let recovered = db.latest_review_verdict(&cycle_root_id).unwrap().unwrap();
    assert!(recovered.revision_task_id.is_some());
}
