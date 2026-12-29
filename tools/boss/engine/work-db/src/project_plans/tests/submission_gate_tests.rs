use super::*;
use boss_protocol::{GatekeeperResolution, ProjectPlanReviewStatus, ProjectPlanReviewVerdict, TaskStatus};

const PR_URL: &str = "https://github.com/o/r/pull/7";

fn gated() -> ProposalApplyFlags {
    ProposalApplyFlags::default()
        .with_background_coordinator(true)
        .with_project_plan_submission_gate(true)
}

fn submit_flagged(
    db: &WorkDb,
    design: &str,
    execution: &str,
    plan: &ProjectPlan,
    head: &str,
    flags: ProposalApplyFlags,
) -> boss_protocol::WorkerProposal {
    static KEY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let key = format!("gate-{}", KEY.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let payload = ProjectPlanProposalPayload {
        design_task_id: design.to_owned(),
        submitted_execution_id: execution.to_owned(),
        pr_url: Some(PR_URL.to_owned()),
        pr_head_sha: Some(head.to_owned()),
        plan: plan.clone(),
    };
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: execution,
            work_item_id: &db.get_execution(execution).unwrap().work_item_id,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: &key,
        },
        flags,
    )
    .unwrap()
    .unwrap()
    .proposal
}

fn request_changes(db: &WorkDb, design: &str, findings: &[&str]) {
    let binding = claim_review_event(db, design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Request changes."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: findings.iter().map(|finding| (*finding).to_owned()).collect(),
            question: None,
        },
    )
    .unwrap();
}

fn stored(db: &WorkDb, design: &str) -> boss_protocol::ProjectPlanRecord {
    db.project_plan_for_design_task(design).unwrap().unwrap()
}

fn unbind_pr(db: &WorkDb, design: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = NULL, pr_head_sha = NULL WHERE id = ?1",
            [design],
        )
        .unwrap();
}

#[test]
fn plan_without_a_doc_pr_is_rejected_and_uses_no_review_round() {
    let (_dir, db, design, execution) = fixture();
    unbind_pr(&db, &design);

    let rejected = submit_flagged(&db, &design, &execution, &plan("A"), "head-1", gated());
    assert_eq!(rejected.state, ProposalState::Rejected);
    let reason = rejected.decision_reason.unwrap();
    assert!(reason.contains("has no pull request"), "{reason}");
    assert!(reason.contains("propose pr-created"), "{reason}");
    assert!(db.project_plan_for_design_task(&design).unwrap().is_none());
    assert!(db.get_active_gatekeeper_event_for_item(&design).unwrap().is_none());

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![design, PR_URL])
        .unwrap();
    let accepted = submit_flagged(&db, &design, &execution, &plan("A"), "head-1", gated());
    assert_eq!(accepted.state, ProposalState::Applied);
    assert_eq!(stored(&db, &design).review.round, 1);
}

#[test]
fn unchanged_resubmission_is_refused_with_the_findings_and_not_counted() {
    let (_dir, db, design, execution) = fixture();
    submit_flagged(&db, &design, &execution, &plan("A"), "head-1", gated());
    request_changes(&db, &design, &["Split the transport.", "Name the repository."]);
    let before = stored(&db, &design);

    // Rewording the notes addresses nothing.
    let mut reworded = plan("A");
    reworded.notes = "Addressed the review.".to_owned();
    for resubmission in [plan("A"), reworded] {
        let refused = submit_flagged(&db, &design, &execution, &resubmission, "head-1", gated());
        assert_eq!(refused.state, ProposalState::Rejected);
        let reason = refused.decision_reason.unwrap();
        assert!(reason.contains("none of the outstanding review findings were addressed"));
        assert!(reason.contains("1. Split the transport.\n2. Name the repository."));
        assert_eq!(stored(&db, &design), before);
    }
    assert!(db.get_active_gatekeeper_event_for_item(&design).unwrap().is_none());
}

#[test]
fn a_changed_plan_or_document_head_counts_as_a_new_round() {
    let (_dir, db, design, execution) = fixture();
    submit_flagged(&db, &design, &execution, &plan("A"), "head-1", gated());
    request_changes(&db, &design, &["Split the transport."]);

    let changed_plan = submit_flagged(&db, &design, &execution, &plan("B"), "head-1", gated());
    assert_eq!(changed_plan.state, ProposalState::Applied);
    assert_eq!(stored(&db, &design).review.round, 2);
    request_changes(&db, &design, &["Split the transport."]);

    // A moved document head with the same entries is a new review round: the
    // reviewer must read the updated design doc. The series does not reset.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
            params![design, "head-2"],
        )
        .unwrap();
    let pushed_doc = submit_flagged(&db, &design, &execution, &plan("B"), "head-2", gated());
    assert_eq!(pushed_doc.state, ProposalState::Applied);
    let record = stored(&db, &design);
    assert_eq!(record.review.round, 3);
    assert_eq!(record.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(record.pr_head_sha.as_deref(), Some("head-2"));
    let event = db
        .get_active_gatekeeper_event_for_item(&design)
        .unwrap()
        .expect("a document-head change must queue editorial review");
    let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
    assert_eq!(payload["pr_head_sha"], "head-2");
    assert_eq!(payload["review_round"], 3);
}

#[test]
fn switching_the_gate_off_restores_review_of_both_submissions() {
    let (_dir, db, design, execution) = fixture();
    unbind_pr(&db, &design);
    let off = gated().with_project_plan_submission_gate(false);

    let no_pr = submit_flagged(&db, &design, &execution, &plan("A"), "head-1", off);
    assert_eq!(no_pr.state, ProposalState::Applied);
    request_changes(&db, &design, &["Link the doc PR."]);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2, pr_head_sha = ?3 WHERE id = ?1",
            params![design, PR_URL, "head-2"],
        )
        .unwrap();
    let pushed_doc = submit_flagged(&db, &design, &execution, &plan("A"), "head-2", off);
    assert_eq!(pushed_doc.state, ProposalState::Applied);
    let record = stored(&db, &design);
    assert_eq!(record.review.round, 2);
    assert_eq!(record.review.status, ProjectPlanReviewStatus::Pending);
    assert!(db.get_active_gatekeeper_event_for_item(&design).unwrap().is_some());
}

/// Quoting internal ids, section headings and line breaks must not stop the
/// card being raised, or shorten what the owner reads.
const AWKWARD_FINDING: &str = "Row T12 and the new-repo row both own BUILD.bazel.\nNo:\nrepo exists for it yet.";

fn drive_to_round_limit(db: &WorkDb, design: &str, execution: &str, before_last: impl FnOnce()) {
    db.set_project_plan_convergence_review(false).unwrap();
    let findings = [AWKWARD_FINDING, "One row targets a repository that does not exist."];
    for round in 1..=2 {
        submit_flagged(
            db,
            design,
            execution,
            &plan(&format!("Attempt {round}")),
            "head-1",
            gated(),
        );
        request_changes(db, design, &findings);
    }
    submit_flagged(db, design, execution, &plan("Attempt 3"), "head-1", gated());
    before_last();
    request_changes(db, design, &findings);
}

fn open_card(db: &WorkDb, design: &str) -> boss_protocol::OperatorQuestionRecord {
    let id = stored(db, design).review.escalation_question_id.expect("owner card");
    db.list_operator_questions(design)
        .unwrap()
        .into_iter()
        .find(|record| record.question.id == id)
        .unwrap()
}

#[test]
fn round_limit_card_lists_every_finding_and_states_what_each_answer_does() {
    let (_dir, db, design, execution) = fixture();
    drive_to_round_limit(&db, &design, &execution, || {});

    let card = open_card(&db, &design).question;
    assert_eq!(
        card.text,
        "Plan review reached its round limit with 2 open findings. Approve as-is (Yes), or send back (No)?"
    );
    let explanation = card.explanation;
    assert!(explanation.contains(
        "1. Row T12 and the new-repo row both own BUILD.bazel.\n   > No:\n   repo exists for it yet.\n\
         2. One row targets a repository that does not exist.\n\
         Yes:\n"
    ));
    assert!(explanation.contains("1 implementation task will be created once the design PR merges:\n\n- Attempt 3\n"));
    assert!(explanation.contains("No:\nCreates no tasks. The open findings are added to the design task"));
    let lower = explanation.to_lowercase();
    assert!(
        !lower.contains("despite") && !lower.contains("editorial findings"),
        "{explanation}"
    );
}

#[test]
fn round_limit_card_for_a_merged_design_says_no_tasks_come_from_declining() {
    let (_dir, db, design, execution) = fixture();
    drive_to_round_limit(&db, &design, &execution, || {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1",
                params![design, TaskStatus::Done.as_str()],
            )
            .unwrap();
    });

    assert_eq!(stored(&db, &design).review.status, ProjectPlanReviewStatus::Escalated);
    let card = open_card(&db, &design).question;
    assert!(card.text.ends_with("Approve as-is (Yes), or leave it unapproved (No)?"));
    assert!(
        card.explanation
            .contains("now, because the design PR has already merged")
    );
    assert!(card.explanation.contains("No:\nCreates no implementation tasks."));
    assert!(
        card.explanation
            .contains("2. One row targets a repository that does not exist.")
    );
}

#[test]
fn a_withdrawn_round_limit_card_is_raised_again_with_its_findings() {
    let (_dir, db, design, execution) = fixture();
    drive_to_round_limit(&db, &design, &execution, || {});
    let first = open_card(&db, &design);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn' WHERE id = ?1",
            [&first.question.id],
        )
        .unwrap();

    assert_eq!(db.enqueue_project_plan_reviews().unwrap().len(), 0);
    let again = open_card(&db, &design);
    assert_ne!(again.question.id, first.question.id);
    assert_eq!(again.question.explanation, first.question.explanation);
}

#[test]
fn a_design_repo_pull_request_can_be_reported_while_the_gate_is_on() {
    let (_dir, db, design, execution) = fixture();
    unbind_pr(&db, &design);
    db.connect()
        .unwrap()
        .execute("UPDATE products SET design_repo = 'git@github.com:o/designs.git'", [])
        .unwrap();
    let report = |key: &str, flags: ProposalApplyFlags| {
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &design,
                kind: ProposalKind::PrCreated,
                payload_json: r#"{"pr_url":"https://github.com/o/designs/pull/3"}"#,
                idempotency_key: key,
            },
            flags,
        )
        .unwrap()
        .unwrap()
        .proposal
    };

    let off = gated().with_project_plan_submission_gate(false);
    assert_eq!(report("report-off", off).state, ProposalState::Rejected);
    assert_eq!(report("report-on", gated()).state, ProposalState::Applied);
    assert_eq!(
        task(&db, &design).pr_url.as_deref(),
        Some("https://github.com/o/designs/pull/3")
    );
}
