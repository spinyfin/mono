use super::*;

/// A running revision execution of `design`, as a design revision would have.
fn design_revision_execution(db: &WorkDb, design: &str) -> (String, String) {
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(db, design).product_id)
                .project_id(task(db, design).project_id.unwrap())
                .name("Revise design intro")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active' WHERE id = ?1",
            params![revision.id, design],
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

/// The revision pushed a new commit to the design PR.
fn move_pr_head(db: &WorkDb, design: &str, head: &str) {
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", params![design, head])
        .unwrap();
}

fn resolve_review(db: &WorkDb, design: &str, verdict: ProjectPlanReviewVerdict) {
    let binding = claim_review_event(db, design);
    let findings = match verdict {
        ProjectPlanReviewVerdict::Approve => vec![],
        _ => vec!["Split the transport slice.".to_owned()],
    };
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Recorded plan review."),
        GatekeeperResolution::ProjectPlanReview {
            verdict,
            findings,
            question: None,
        },
    )
    .unwrap();
}

fn review_event_count(db: &WorkDb, design: &str) -> usize {
    db.gatekeeper_digest_filtered(None, Some(design), 50)
        .unwrap()
        .events
        .len()
}

fn open_question_count(db: &WorkDb, item: &str) -> usize {
    db.list_operator_questions(item)
        .unwrap()
        .iter()
        .filter(|q| q.status == boss_protocol::OperatorQuestionStatus::Open)
        .count()
}

/// The approved plan stays approved: same round and history, no new review
/// event, no owner card, and the revision may declare delivery.
fn assert_approval_kept(db: &WorkDb, design: &str, revision: &str, revision_execution: &str, round: u32) {
    let stored = db.project_plan_for_design_task(design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(stored.review.round, round);
    assert_eq!(stored.review.history.len(), round as usize);
    assert_eq!(stored.submitted_execution_id, revision_execution);
    assert!(db.get_active_gatekeeper_event_for_item(design).unwrap().is_none());
    assert_eq!(open_question_count(db, design), 0);
    assert_eq!(open_question_count(db, revision), 0);
    assert!(
        db.unapproved_project_plan_blocker_for_execution(revision_execution, true)
            .unwrap()
            .is_none()
    );
}

#[test]
fn intro_only_design_revision_keeps_the_approved_plan_without_a_new_round_or_card() {
    let (_dir, db, design, execution) = fixture();
    let approved_plan = plan("Native diff viewer");
    let original = submit_with_bg(&db, &design, &execution, &approved_plan, "design-plan");
    resolve_review(&db, &design, ProjectPlanReviewVerdict::Approve);
    let events_before = review_event_count(&db, &design);

    // The revision only rewrote the intro: new PR head, same plan entries.
    let (revision, revision_execution) = design_revision_execution(&db, &design);
    move_pr_head(&db, &design, "head-2");
    let resubmitted = submit_with_bg(&db, &design, &revision_execution, &approved_plan, "revision-plan");

    assert_eq!(resubmitted.state, ProposalState::Applied);
    let reason = resubmitted.decision_reason.unwrap_or_default();
    assert!(
        reason.contains("approval kept") && reason.contains("editorial review approved (round 1/3)"),
        "{reason}"
    );
    assert_eq!(
        db.find_worker_proposal(&original.id).unwrap().unwrap().state,
        ProposalState::Superseded
    );
    assert_eq!(review_event_count(&db, &design), events_before);
    assert_approval_kept(&db, &design, &revision, &revision_execution, 1);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.pr_head_sha.as_deref(), Some("head-2"));
    assert_eq!(stored.plan, approved_plan);
}

#[test]
fn design_revision_that_changes_an_entry_is_reviewed_normally() {
    let (_dir, db, design, execution) = fixture();
    let approved_plan = plan("Native diff viewer");
    submit_with_bg(&db, &design, &execution, &approved_plan, "design-plan");
    resolve_review(&db, &design, ProjectPlanReviewVerdict::Approve);

    let (_revision, revision_execution) = design_revision_execution(&db, &design);
    move_pr_head(&db, &design, "head-2");
    let mut changed = approved_plan.clone();
    changed.entries[0].estimated_changed_lines = 400;
    submit_with_bg(&db, &design, &revision_execution, &changed, "revision-plan");

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.plan, changed);
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 2);
    let active = db
        .get_active_gatekeeper_event_for_item(&design)
        .unwrap()
        .expect("a changed entry must be reviewed");
    assert_eq!(active.trigger_kind, GatekeeperTriggerKind::ProjectPlanReview);
    assert!(
        db.unapproved_project_plan_blocker_for_execution(&revision_execution, true)
            .unwrap()
            .is_some()
    );
}

#[test]
fn identical_resubmission_after_a_review_rule_change_keeps_the_earlier_approval() {
    let (_dir, db, design, execution) = fixture();
    // Round 1 returns findings; round 2 approves under the earlier rules.
    db.set_project_plan_value_review(false).unwrap();
    db.set_project_plan_scope_review(false).unwrap();
    submit_with_bg(&db, &design, &execution, &plan("Draft"), "round-1");
    resolve_review(&db, &design, ProjectPlanReviewVerdict::RequestChanges);
    let approved_plan = plan("Native diff viewer");
    submit_with_bg(&db, &design, &execution, &approved_plan, "round-2");
    resolve_review(&db, &design, ProjectPlanReviewVerdict::Approve);
    let events_before = review_event_count(&db, &design);

    // The plan-review rules change, then a revision resubmits the same entries.
    db.set_project_plan_value_review(true).unwrap();
    db.set_project_plan_scope_review(true).unwrap();
    let (revision, revision_execution) = design_revision_execution(&db, &design);
    move_pr_head(&db, &design, "head-2");
    let resubmitted = submit_with_bg(&db, &design, &revision_execution, &approved_plan, "round-3");

    assert_eq!(resubmitted.state, ProposalState::Applied);
    assert_eq!(review_event_count(&db, &design), events_before);
    assert_approval_kept(&db, &design, &revision, &revision_execution, 2);
}

#[test]
fn kill_switch_off_restores_re_review_of_an_identical_plan_on_a_new_head() {
    let (_dir, db, design, execution) = fixture();
    db.set_project_plan_keep_approved_entries(false).unwrap();
    let approved_plan = plan("Native diff viewer");
    submit_with_bg(&db, &design, &execution, &approved_plan, "design-plan");
    resolve_review(&db, &design, ProjectPlanReviewVerdict::Approve);

    let (_revision, revision_execution) = design_revision_execution(&db, &design);
    move_pr_head(&db, &design, "head-2");
    submit_with_bg(&db, &design, &revision_execution, &approved_plan, "revision-plan");

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 2);
    assert!(db.get_active_gatekeeper_event_for_item(&design).unwrap().is_some());
}

#[test]
fn notes_and_confidence_do_not_count_as_plan_changes() {
    let approved = plan("Native diff viewer");
    let mut reworded = approved.clone();
    reworded.notes = "Rewritten summary of the breakdown size.".to_owned();
    reworded.confidence = boss_protocol::Confidence::Low;
    assert!(keep_approved::same_plan_entries(&approved, &reworded));

    let mut added_edge = approved.clone();
    added_edge.edges.push(ProposedEdge {
        dependent: "Native diff viewer".into(),
        prerequisite: "task-1".into(),
    });
    assert!(!keep_approved::same_plan_entries(&approved, &added_edge));
}

#[test]
fn same_head_approval_rebinds_with_keep_entries_switch_off() {
    let (_dir, db, design, execution) = fixture();
    db.set_project_plan_keep_approved_entries(false).unwrap();
    let approved_plan = plan("Native diff viewer");
    let original = submit_with_bg(&db, &design, &execution, &approved_plan, "design-plan");
    resolve_review(&db, &design, ProjectPlanReviewVerdict::Approve);
    let before = db.project_plan_for_design_task(&design).unwrap().unwrap();
    let events_before = review_event_count(&db, &design);
    let (revision, revision_execution) = design_revision_execution(&db, &design);

    let resubmitted = submit_with_bg(&db, &design, &revision_execution, &approved_plan, "revision-plan");

    assert_eq!(resubmitted.state, ProposalState::Applied);
    assert_eq!(
        db.find_worker_proposal(&original.id).unwrap().unwrap().state,
        ProposalState::Superseded
    );
    assert_eq!(review_event_count(&db, &design), events_before);
    assert_approval_kept(&db, &design, &revision, &revision_execution, 1);
    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    let stored_proposal: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1",
            [&design],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_proposal, resubmitted.id);
    assert_eq!(stored.pr_head_sha, before.pr_head_sha);
    assert_eq!(stored.plan, before.plan);
    assert_eq!(stored.review, before.review);
}

#[test]
fn materialization_from_an_approved_plan_records_who_approved_it() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Native diff viewer"), "design-plan");
    let design_task = task(&db, &design);
    let project_id = design_task.project_id.unwrap();
    let run = db
        .claim_planner_run(crate::ClaimPlannerRunInput {
            project_id: &project_id,
            product_id: &design_task.product_id,
            design_task_id: Some(&design),
            caller: "merge_trigger",
        })
        .unwrap()
        .unwrap();
    db.update_planner_run(&run.id, crate::PlannerRunPatch::builder().model("stored-plan").build())
        .unwrap();

    let pending = db.materialization_trigger(&project_id, &run.id, "stored-plan").unwrap();
    assert!(matches!(
        pending,
        boss_protocol::CreationTrigger::StoredDesignPlan { .. }
    ));
    resolve_review(&db, &design, ProjectPlanReviewVerdict::Approve);

    let trigger = db.materialization_trigger(&project_id, &run.id, "stored-plan").unwrap();
    assert!(
        matches!(
            &trigger,
            boss_protocol::CreationTrigger::ApprovedDesignPlan {
                design_task_id,
                plan_proposal_id: Some(_),
                approved_by: Some(_),
                approved_at: Some(_),
                ..
            } if *design_task_id == design
        ),
        "{trigger:?}"
    );

    // A run the stored plan did not drive is not attributed to its approval.
    let trigger = db
        .materialization_trigger(&project_id, &run.id, "another-model")
        .unwrap();
    assert!(
        matches!(
            &trigger,
            boss_protocol::CreationTrigger::DesignPlanner { design_task_id: Some(id), .. } if *id == design
        ),
        "{trigger:?}"
    );
}
