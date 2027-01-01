use super::*;
use boss_protocol::{
    CREATED_VIA_DOC_COMMENT_PREFIX, CREATED_VIA_MAC_APP, CREATED_VIA_PR_REVIEW_PREFIX,
    DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS, GatekeeperEventState, GatekeeperResolution, OperatorQuestionStatus,
    ProjectPlanConvergence, ProjectPlanConvergenceSummary, ProjectPlanReviewStatus, ProjectPlanReviewVerdict,
    ProjectPlanSimplerApproach,
};

fn design_revision_with_origin(db: &WorkDb, design: &str, created_via: &str) -> (String, String) {
    design_revision_named(db, design, created_via, "Revise the design")
}

fn design_revision_named(db: &WorkDb, design: &str, created_via: &str, name: &str) -> (String, String) {
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(db, design).product_id)
                .project_id(task(db, design).project_id.unwrap())
                .name(name)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active', created_via = ?3 WHERE id = ?1",
            params![revision.id, design, created_via],
        )
        .unwrap();
    let execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    (revision.id, execution.id)
}

fn restart_revision_run(db: &WorkDb, revision_id: &str) -> String {
    db.create_execution(
        crate::CreateExecutionInput::builder()
            .work_item_id(revision_id.to_owned())
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap()
    .id
}

fn request_changes(db: &WorkDb, design: &str, finding: &str) {
    let binding = claim_review_event(db, design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome(finding),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::RequestChanges,
            findings: vec![finding.to_owned()],
            question: None,
        },
    )
    .unwrap();
}

fn escalate_at_cap(db: &WorkDb, design: &str, finding: &str) {
    let binding = claim_review_event(db, design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome(finding),
        GatekeeperResolution::ProjectPlanConvergenceEscalation {
            assessment: ProjectPlanConvergence {
                trend: "Review keeps finding gaps.".into(),
                cause: "The plan grows without closing findings.".into(),
                cost_assessment: "Existing coverage is enough for the remaining work.".into(),
                simpler_approach: Some(ProjectPlanSimplerApproach {
                    description: "Keep the change small.".into(),
                    gives_up: "Extra coverage.".into(),
                    dropped_requirement: "Full coverage.".into(),
                }),
                no_simpler_approach: None,
                summary: Some(ProjectPlanConvergenceSummary {
                    cause: "The plan keeps growing.".into(),
                    approach: Some("Keep the change small.".into()),
                    gives_up: Some("Extra coverage.".into()),
                    no_simpler_approach: None,
                }),
            },
            findings: vec![finding.to_owned()],
        },
    )
    .unwrap();
}

fn approve_plan(db: &WorkDb, design: &str) {
    let binding = claim_review_event(db, design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Approve the plan."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve,
            findings: vec![],
            question: None,
        },
    )
    .unwrap();
}

fn advance_to_round_three_approval(db: &WorkDb, design: &str, execution: &str) {
    for round in 1..DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            db,
            design,
            execution,
            &plan(&format!("Draft {round}")),
            &format!("orig-{round}"),
        );
        request_changes(db, design, &format!("Fix round {round}"));
    }
    submit_with_bg(db, design, execution, &plan("Approved at cap"), "orig-3");
    approve_plan(db, design);
    let stored = db.project_plan_for_design_task(design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(stored.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
    assert_eq!(stored.review.history.len(), 3);
}

fn open_owner_question_count(db: &WorkDb, design: &str) -> usize {
    db.list_operator_questions(design)
        .unwrap()
        .iter()
        .filter(|q| q.status == OperatorQuestionStatus::Open)
        .count()
}

#[test]
fn person_requested_revision_starts_a_new_review_series_without_asking_the_owner() {
    let (_dir, db, design, execution) = fixture();
    advance_to_round_three_approval(&db, &design, &execution);

    let (_revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    submit_with_bg(&db, &design, &rev_exec, &plan("Owner-requested split"), "human-r1");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(pending.review.round, 1);
    assert_eq!(pending.review.history.len(), 3);
    assert_eq!(open_owner_question_count(&db, &design), 0);

    let event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
    assert_eq!(payload["review_round"], 1);
    assert_eq!(payload["review_series"], 2);
    assert_eq!(payload["prior_rounds"].as_array().unwrap().len(), 3);
    assert!(
        payload["review_series_note"]
            .as_str()
            .is_some_and(|note| note.contains("person requested this design revision")),
        "expected series note, got {:?}",
        payload["review_series_note"]
    );

    request_changes(&db, &design, "Split the owner-requested slice.");
    let after = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert_eq!(after.review.round, 1);
    assert_eq!(after.review.history.len(), 4);
    assert!(after.review.escalation_question_id.is_none());
    assert_eq!(open_owner_question_count(&db, &design), 0);
}

#[test]
fn three_failed_rounds_inside_one_person_requested_revision_still_ask_the_owner() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Initial"), "orig-1");
    approve_plan(&db, &design);

    let (revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    for round in 1..=DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            &db,
            &design,
            &rev_exec,
            &plan(&format!("Human attempt {round}")),
            &format!("human-{round}"),
        );
        let finding = format!("Human round {round} still bundled.");
        if round < DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
            request_changes(&db, &design, &finding);
        } else {
            escalate_at_cap(&db, &design, &finding);
        }
        let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
        if round < DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
            assert_eq!(stored.review.status, ProjectPlanReviewStatus::ChangesRequested);
            assert_eq!(stored.review.round, round);
            assert!(stored.review.escalation_question_id.is_none());
        } else {
            assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
            assert_eq!(stored.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
            assert!(stored.review.escalation_question_id.is_some());
            assert_eq!(open_owner_question_count(&db, &revision), 1);
        }
    }
}

#[test]
fn engine_created_revision_does_not_reset_the_round_count() {
    let (_dir, db, design, execution) = fixture();
    advance_to_round_three_approval(&db, &design, &execution);

    let (_revision, rev_exec) =
        design_revision_with_origin(&db, &design, &format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_review"));
    submit_with_bg(&db, &design, &rev_exec, &plan("Review-findings follow-up"), "engine-r4");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(
        pending.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS,
        "engine-created revisions must keep the existing cap"
    );

    escalate_at_cap(&db, &design, "Still bundled after the review-findings revision.");
    let after = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after.review.status, ProjectPlanReviewStatus::Escalated);
    assert!(after.review.escalation_question_id.is_some());
}

#[test]
fn restarted_run_of_the_same_person_requested_revision_keeps_its_count() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Initial"), "orig-1");
    approve_plan(&db, &design);

    let (revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    submit_with_bg(&db, &design, &rev_exec, &plan("Human first try"), "human-r1");
    request_changes(&db, &design, "Split the requested slice.");
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.round,
        1
    );

    let restarted = restart_revision_run(&db, &revision);
    submit_with_bg(&db, &design, &restarted, &plan("Human second try"), "human-r2");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(pending.review.round, 2);
}

#[test]
fn unchanged_resubmission_from_a_person_requested_revision_does_not_start_a_new_review() {
    let (_dir, db, design, execution) = fixture();
    advance_to_round_three_approval(&db, &design, &execution);
    let events_before = db
        .gatekeeper_digest_filtered(None, Some(&design), 20)
        .unwrap()
        .events
        .len();

    let (_revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    let resub = submit_with_bg(&db, &design, &rev_exec, &plan("Approved at cap"), "human-same");
    assert_eq!(resub.state, ProposalState::Applied);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(stored.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
    assert!(
        db.get_active_gatekeeper_event_for_item(&design).unwrap().is_none(),
        "unchanged resubmission must not enqueue a new review"
    );
    let events_after = db
        .gatekeeper_digest_filtered(None, Some(&design), 20)
        .unwrap()
        .events
        .len();
    assert_eq!(events_after, events_before);
}

#[test]
fn comment_triggered_design_revision_also_starts_a_new_series() {
    let (_dir, db, design, execution) = fixture();
    advance_to_round_three_approval(&db, &design, &execution);

    let (_revision, rev_exec) =
        design_revision_with_origin(&db, &design, &format!("{CREATED_VIA_DOC_COMMENT_PREFIX}design:doc_1"));
    submit_with_bg(&db, &design, &rev_exec, &plan("Comment-requested change"), "doc-r1");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.round, 1);
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
}

#[test]
fn kill_switch_off_keeps_counting_toward_the_same_cap() {
    let (_dir, db, design, execution) = fixture();
    db.set_project_plan_human_revision_review_rounds(false).unwrap();
    advance_to_round_three_approval(&db, &design, &execution);

    let (_revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    submit_with_bg(&db, &design, &rev_exec, &plan("Would have been round 1"), "off-r");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);

    escalate_at_cap(&db, &design, "Findings after the owner-requested change.");
    let after = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after.review.status, ProjectPlanReviewStatus::Escalated);
}

fn move_pr_head(db: &WorkDb, design: &str, head: &str) {
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", params![design, head])
        .unwrap();
}

fn advance_to_round_three_escalation(db: &WorkDb, design: &str, execution: &str) {
    for round in 1..=DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            db,
            design,
            execution,
            &plan(&format!("Draft {round}")),
            &format!("orig-{round}"),
        );
        if round < DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
            request_changes(db, design, &format!("Fix round {round}"));
        } else {
            escalate_at_cap(db, design, &format!("Fix round {round}"));
        }
    }
    let stored = db.project_plan_for_design_task(design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    assert_eq!(stored.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
    assert!(stored.review.escalation_question_id.is_some());
}

#[test]
fn unchanged_then_changed_submission_from_the_same_person_revision_still_starts_at_round_one() {
    let (_dir, db, design, execution) = fixture();
    advance_to_round_three_approval(&db, &design, &execution);

    let (_revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    let unchanged = submit_with_bg(&db, &design, &rev_exec, &plan("Approved at cap"), "human-same");
    assert_eq!(unchanged.state, ProposalState::Applied);
    let kept = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(kept.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(kept.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
    assert_eq!(kept.submitted_execution_id, rev_exec);

    submit_with_bg(&db, &design, &rev_exec, &plan("Owner-requested split"), "human-changed");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(pending.review.round, 1);
    assert_eq!(open_owner_question_count(&db, &design), 0);

    request_changes(&db, &design, "Split the owner-requested slice.");
    let after = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert_eq!(after.review.round, 1);
    assert!(after.review.escalation_question_id.is_none());
    assert_eq!(open_owner_question_count(&db, &design), 0);
}

#[test]
fn unchanged_moved_head_in_awaiting_merge_cannot_reach_merge_on_an_unread_commit() {
    let (_dir, db, design, execution) = fixture();
    let approved_plan = plan("Approved at cap");
    submit_with_bg(&db, &design, &execution, &approved_plan, "orig-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Disclose S1."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep v1 local.".into()],
        },
    )
    .unwrap();
    let before = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(before.review.status, ProjectPlanReviewStatus::AwaitingMergeApproval);
    let reviewed_head = before
        .review
        .merge_disclosures
        .as_ref()
        .expect("merge disclosures")
        .reviewed_pr_head_sha
        .clone();
    assert_eq!(reviewed_head, "head-1");

    let (_revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    move_pr_head(&db, &design, "head-2");
    let resub = submit_with_bg(&db, &design, &rev_exec, &approved_plan, "human-same");
    assert_eq!(resub.state, ProposalState::Applied);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 1);
    assert_eq!(stored.pr_head_sha.as_deref(), Some("head-2"));
    assert!(stored.review.merge_disclosures.is_none());
    let event = db
        .get_active_gatekeeper_event_for_item(&design)
        .unwrap()
        .expect("a moved document head must queue a fresh editorial review");
    let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
    assert_eq!(payload["pr_head_sha"], "head-2");
    match db
        .preflight_design_plan_merge_signoff(&design, "https://github.com/o/r/pull/7", true, true)
        .unwrap()
    {
        DesignPlanMergePreflight::Refused(reason) => {
            assert!(reason.contains("awaiting editorial review"), "{reason}");
        }
        other => panic!("unread head must not be mergeable, got {other:?}"),
    }
}

#[test]
fn unchanged_moved_head_while_pending_replaces_the_review_event() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Draft"), "orig-1");
    let old_event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    let old_payload: serde_json::Value = serde_json::from_str(&old_event.original_payload_json).unwrap();
    assert_eq!(old_payload["pr_head_sha"], "head-1");

    move_pr_head(&db, &design, "head-2");
    let resub = submit_with_bg(&db, &design, &execution, &plan("Draft"), "orig-head-2");
    assert_eq!(resub.state, ProposalState::Applied);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 1);
    assert_eq!(stored.pr_head_sha.as_deref(), Some("head-2"));

    let (old_state, old_disposition): (String, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT state, disposition FROM gatekeeper_events WHERE id = ?1",
            [&old_event.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(old_state, GatekeeperEventState::Resolved.as_str());
    assert_eq!(old_disposition.as_deref(), Some("superseded_by_newer_event"));

    let new_event = db
        .get_active_gatekeeper_event_for_item(&design)
        .unwrap()
        .expect("the pending review must name the new document head");
    assert_ne!(new_event.id, old_event.id);
    let new_payload: serde_json::Value = serde_json::from_str(&new_event.original_payload_json).unwrap();
    assert_eq!(new_payload["pr_head_sha"], "head-2");

    let old_binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: old_event.id.clone(),
        spawn_token: "tok-bg".to_owned(),
    };
    let stale_verdict = db.resolve_structured_gatekeeper_event(
        &old_binding,
        &review_outcome("Approve the unread head."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep v1 local.".into()],
        },
    );
    assert!(
        stale_verdict.is_err(),
        "a verdict against the unread document head must not record"
    );
}

#[test]
fn person_revision_is_not_reset_when_another_work_item_submits_in_between() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Initial"), "orig-1");
    approve_plan(&db, &design);

    let (_revision_a, rev_a) = design_revision_named(&db, &design, CREATED_VIA_MAC_APP, "Person revision A");
    submit_with_bg(&db, &design, &rev_a, &plan("Human first try"), "human-r1");
    request_changes(&db, &design, "Split the requested slice.");
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.round,
        1
    );

    let (_engine, engine_exec) = design_revision_named(
        &db,
        &design,
        &format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_review"),
        "Engine follow-up revision",
    );
    submit_with_bg(&db, &design, &engine_exec, &plan("Engine follow-up"), "engine-r2");
    let after_engine = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after_engine.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(after_engine.review.round, 2);
    request_changes(&db, &design, "Still bundled after the engine revision.");

    submit_with_bg(&db, &design, &rev_a, &plan("Human second try"), "human-r3");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(pending.review.round, 3);
}

#[test]
fn two_person_revisions_then_the_first_again_continues_the_count() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Initial"), "orig-1");
    approve_plan(&db, &design);

    let (_revision_a, rev_a) = design_revision_named(&db, &design, CREATED_VIA_MAC_APP, "Person revision A");
    submit_with_bg(&db, &design, &rev_a, &plan("Human A first try"), "human-a1");
    request_changes(&db, &design, "Split the requested slice.");
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.round,
        1
    );

    let (_revision_b, rev_b) = design_revision_named(&db, &design, CREATED_VIA_MAC_APP, "Person revision B");
    submit_with_bg(&db, &design, &rev_b, &plan("Human B first try"), "human-b1");
    let after_b = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after_b.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(after_b.review.round, 1);
    request_changes(&db, &design, "B still bundled.");

    submit_with_bg(&db, &design, &rev_a, &plan("Human A second try"), "human-a2");
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(
        pending.review.round, 2,
        "a person revision that already opened a series must continue the count"
    );
}

#[test]
fn kill_switch_off_queues_review_when_the_document_head_moves() {
    let (_dir, db, design, execution) = fixture();
    db.set_project_plan_human_revision_review_rounds(false).unwrap();
    submit_with_bg(&db, &design, &execution, &plan("Draft"), "orig-1");
    request_changes(&db, &design, "Split the transport.");
    assert_eq!(
        db.project_plan_for_design_task(&design).unwrap().unwrap().review.status,
        ProjectPlanReviewStatus::ChangesRequested
    );

    move_pr_head(&db, &design, "head-2");
    let resub = submit_with_bg(&db, &design, &execution, &plan("Draft"), "orig-head-2");
    assert_eq!(resub.state, ProposalState::Applied);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 2);
    let event = db
        .get_active_gatekeeper_event_for_item(&design)
        .unwrap()
        .expect("flag off must restore head-sensitive review routing");
    let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json).unwrap();
    assert_eq!(payload["pr_head_sha"], "head-2");
}

#[test]
fn person_requested_revision_starts_at_round_one_when_the_stored_plan_is_escalated() {
    let (_dir, db, design, execution) = fixture();
    advance_to_round_three_escalation(&db, &design, &execution);
    assert_eq!(open_owner_question_count(&db, &design), 1);

    let (_engine, engine_exec) = design_revision_named(
        &db,
        &design,
        &format!("{CREATED_VIA_PR_REVIEW_PREFIX}exec_review"),
        "Engine revision while escalated",
    );
    let engine_refused = submit_with_bg(
        &db,
        &design,
        &engine_exec,
        &plan("Engine while escalated"),
        "engine-esc",
    );
    assert_eq!(engine_refused.state, ProposalState::Rejected);

    let (_revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    let applied = submit_with_bg(&db, &design, &rev_exec, &plan("Owner-requested split"), "human-esc");
    assert_eq!(applied.state, ProposalState::Applied);
    let pending = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(pending.review.round, 1);
    assert!(pending.review.escalation_question_id.is_none());
    assert_eq!(open_owner_question_count(&db, &design), 0);

    request_changes(&db, &design, "Split the owner-requested slice.");
    let after = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert_eq!(after.review.round, 1);
    assert!(after.review.escalation_question_id.is_none());
    assert_eq!(open_owner_question_count(&db, &design), 0);
}

#[test]
fn person_requested_doc_only_change_after_round_three_awaiting_merge_starts_at_round_one() {
    let (_dir, db, design, execution) = fixture();
    for round in 1..DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            &db,
            &design,
            &execution,
            &plan(&format!("Draft {round}")),
            &format!("orig-{round}"),
        );
        request_changes(&db, &design, &format!("Fix round {round}"));
    }
    let reviewed_plan = plan("Awaiting merge at cap");
    submit_with_bg(&db, &design, &execution, &reviewed_plan, "orig-3");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Disclose S1."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: false,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep v1 local.".into()],
        },
    )
    .unwrap();
    let before = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(before.review.status, ProjectPlanReviewStatus::AwaitingMergeApproval);
    assert_eq!(before.review.round, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS);
    assert_eq!(
        before
            .review
            .merge_disclosures
            .as_ref()
            .expect("merge disclosures")
            .reviewed_pr_head_sha,
        "head-1"
    );

    let (_revision, rev_exec) = design_revision_with_origin(&db, &design, CREATED_VIA_MAC_APP);
    move_pr_head(&db, &design, "head-2");
    let resub = submit_with_bg(&db, &design, &rev_exec, &reviewed_plan, "human-doc-only");
    assert_eq!(resub.state, ProposalState::Applied);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 1);
    assert_eq!(stored.pr_head_sha.as_deref(), Some("head-2"));
    assert!(stored.review.merge_disclosures.is_none());
    assert_eq!(open_owner_question_count(&db, &design), 0);

    request_changes(&db, &design, "Clarify the updated doc section.");
    let after = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert_eq!(after.review.round, 1);
    assert!(after.review.escalation_question_id.is_none());
    assert_eq!(open_owner_question_count(&db, &design), 0);
}
