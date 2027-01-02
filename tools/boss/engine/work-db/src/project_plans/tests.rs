use super::*;
use boss_protocol::{
    CreateProjectInput, EffortLevel, ExecutionKind, ExecutionStatus, ProjectPlan, ProjectPlanEntry, ProposalKind,
    ProposalState, ProposedEdge, TaskKind,
};

fn plan(title: &str) -> ProjectPlan {
    ProjectPlan {
        entries: vec![ProjectPlanEntry {
            target_repo_remote_url: None,
            handle: None,
            id: None,
            title: title.to_owned(),
            kind: TaskKind::ProjectTask,
            deliverables: vec!["Ship it".to_owned()],
            likely_changed_files: vec!["src/lib.rs".to_owned()],
            estimated_changed_files: 1,
            estimated_changed_lines: 100,
            generated_deletions: None,
            effort: EffortLevel::Small,
            reasoning: "One reviewable unit.".to_owned(),
            description: "Implement it.".to_owned(),
            ordinal: None,
            deferred: false,
        }],
        edges: vec![],
        merge_order_hints: vec![],
        confidence: Default::default(),
        notes: "One bounded unit per entry.".to_owned(),
    }
}

fn fixture() -> (tempfile::TempDir, WorkDb, String, String) {
    let (dir, db) = crate::test_support::open_db();
    let product = crate::test_support::create_test_product(&db);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project plan".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design_task = db
        .list_tasks(&product.id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(design_task.id.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/7', pr_head_sha = 'head-1' WHERE id = ?1",
            [&design_task.id],
        )
        .unwrap();
    (dir, db, design_task.id, execution.id)
}

fn task(db: &WorkDb, id: &str) -> boss_protocol::Task {
    match db.get_work_item(id).unwrap() {
        boss_protocol::WorkItem::Task(task) => task,
        other => panic!("expected task, got {other:?}"),
    }
}

fn submit(
    db: &WorkDb,
    design_task_id: &str,
    execution_id: &str,
    plan: &ProjectPlan,
    key: &str,
) -> boss_protocol::WorkerProposal {
    let payload = ProjectPlanProposalPayload {
        design_task_id: design_task_id.to_owned(),
        submitted_execution_id: execution_id.to_owned(),
        pr_url: Some("https://github.com/o/r/pull/7".to_owned()),
        pr_head_sha: Some("head-1".to_owned()),
        plan: plan.clone(),
        continues: vec![],
    };
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id,
        work_item_id: &db.get_execution(execution_id).unwrap().work_item_id,
        kind: ProposalKind::ProjectPlan,
        payload_json: &serde_json::to_string(&payload).unwrap(),
        idempotency_key: key,
    })
    .unwrap()
    .unwrap()
    .proposal
}

#[test]
fn migration_creates_current_plan_projection() {
    let (_dir, db) = crate::test_support::open_db();
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'project_plan_proposals'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn latest_valid_plan_replaces_the_prior_plan_and_binds_pr_head() {
    let (_dir, db, design_task_id, execution_id) = fixture();
    let first = submit(&db, &design_task_id, &execution_id, &plan("First"), "plan-1");
    assert_eq!(first.state, ProposalState::Applied);
    let stored = db.project_plan_for_design_task(&design_task_id).unwrap().unwrap();
    assert_eq!(stored.plan, plan("First"));
    assert_eq!(stored.plan.entries[0].title, "First");
    assert_eq!(stored.pr_head_sha.as_deref(), Some("head-1"));
    assert_eq!(stored.pr_url.as_deref(), Some("https://github.com/o/r/pull/7"));

    let second = submit(&db, &design_task_id, &execution_id, &plan("Second"), "plan-2");
    assert_eq!(second.state, ProposalState::Applied);
    let stored = db.project_plan_for_design_task(&design_task_id).unwrap().unwrap();
    assert_eq!(stored.plan, plan("Second"));
    assert_eq!(stored.plan.entries[0].title, "Second");
    let first_after = db.find_worker_proposal(&first.id).unwrap().unwrap();
    assert_eq!(first_after.state, ProposalState::Superseded);
}

#[test]
fn invalid_replacement_is_rejected_and_leaves_latest_valid_plan_untouched() {
    let (_dir, db, design_task_id, execution_id) = fixture();
    submit(&db, &design_task_id, &execution_id, &plan("Valid"), "plan-1");
    let mut invalid = plan("Invalid");
    invalid.entries[0].deliverables = vec!["a".into(), "b".into(), "c".into(), "d".into()];
    let rejected = submit(&db, &design_task_id, &execution_id, &invalid, "plan-2");
    assert_eq!(rejected.state, ProposalState::Rejected);
    assert!(
        rejected
            .decision_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("major deliverables exceeds limit of 3"))
    );
    let stored = db.project_plan_for_design_task(&design_task_id).unwrap().unwrap();
    assert_eq!(stored.plan.entries[0].title, "Valid");
}

#[test]
fn project_lookup_returns_the_current_design_plan() {
    let (_dir, db, design_task_id, execution_id) = fixture();
    let project_id = task(&db, &design_task_id).project_id.unwrap();
    submit(&db, &design_task_id, &execution_id, &plan("Lookup"), "plan-1");
    let stored = db.project_plan_for_project(&project_id).unwrap().unwrap();
    assert_eq!(stored.plan.entries[0].title, "Lookup");
}

#[test]
fn entry_title_may_not_duplicate_the_design_task() {
    let (_dir, db, design_task_id, execution_id) = fixture();
    let design_name = task(&db, &design_task_id).name;
    let rejected = submit(&db, &design_task_id, &execution_id, &plan(&design_name), "plan-1");
    assert_eq!(rejected.state, ProposalState::Rejected);
    assert!(
        rejected
            .decision_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("duplicates existing task")),
        "{:?}",
        rejected.decision_reason
    );
}

#[test]
fn edge_to_existing_task_is_accepted_by_storage_validation() {
    let (_dir, db, design_task_id, execution_id) = fixture();
    let project_id = task(&db, &design_task_id).project_id.unwrap();
    let existing = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design_task_id).product_id)
                .project_id(project_id)
                .name("Existing task")
                .build(),
        )
        .unwrap();
    let mut with_edge = plan("Depends on existing");
    with_edge.edges.push(ProposedEdge {
        dependent: "Depends on existing".to_owned(),
        prerequisite: existing.id,
    });
    let proposal = submit(&db, &design_task_id, &execution_id, &with_edge, "plan-1");
    assert_eq!(proposal.state, ProposalState::Applied);
}
#[test]
fn repeated_replacements_can_restore_an_earlier_plan_without_spending_the_cap() {
    let (_dir, db, design, execution) = fixture();
    for index in 0..12 {
        let title = if index % 2 == 0 { "A" } else { "B" };
        let proposal = submit(&db, &design, &execution, &plan(title), &format!("plan-{index}"));
        assert_eq!(proposal.state, ProposalState::Applied);
        assert_eq!(
            db.project_plan_for_design_task(&design).unwrap().unwrap().plan,
            plan(title)
        );
    }
}

#[test]
fn design_revision_uses_the_design_identity_and_supersedes_its_plan() {
    let (_dir, db, design, execution) = fixture();
    let first = submit(&db, &design, &execution, &plan("Original"), "original");
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design).product_id)
                .project_id(task(&db, &design).project_id.unwrap())
                .name("Revise design")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
            params![revision.id, design],
        )
        .unwrap();
    let revision_execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let context = db.project_plan_validation_context(&revision_execution.id).unwrap();
    assert_eq!(context.design_task_id, design);
    assert_eq!(context.pr_head_sha.as_deref(), Some("head-1"));
    let updated = submit(&db, &design, &revision_execution.id, &plan("Updated"), "updated");
    assert_eq!(updated.state, ProposalState::Applied);
    assert_eq!(
        db.find_worker_proposal(&first.id).unwrap().unwrap().state,
        ProposalState::Superseded
    );
}

#[test]
fn cycle_through_another_project_is_rejected_at_submission() {
    let (_dir, db, design, execution) = fixture();
    let owner = task(&db, &design);
    let other = db
        .create_project(CreateProjectInput {
            product_id: owner.product_id.clone(),
            name: "Other".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let make_task = |name: &str, project: String| {
        db.create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(owner.product_id.clone())
                .project_id(project)
                .name(name)
                .build(),
        )
        .unwrap()
    };
    let e = make_task("E", owner.project_id.clone().unwrap());
    let f = make_task("F", owner.project_id.unwrap());
    let x = make_task("X", other.id);
    for (dependent, prerequisite) in [(&e.id, &x.id), (&x.id, &f.id)] {
        db.add_dependency(boss_protocol::AddDependencyInput {
            dependent: dependent.clone(),
            prerequisite: prerequisite.clone(),
            relation: None,
        })
        .unwrap();
    }
    let mut cyclic = plan("N");
    cyclic.edges = vec![
        ProposedEdge {
            dependent: "N".into(),
            prerequisite: e.id,
        },
        ProposedEdge {
            dependent: f.id,
            prerequisite: "N".into(),
        },
    ];
    let rejected = submit(&db, &design, &execution, &cyclic, "cycle");
    assert_eq!(rejected.state, ProposalState::Rejected);
    assert!(rejected.decision_reason.unwrap().contains("dependency cycle"));
    assert!(db.project_plan_for_design_task(&design).unwrap().is_none());
}

fn submit_with_bg(
    db: &WorkDb,
    design_task_id: &str,
    execution_id: &str,
    plan: &ProjectPlan,
    key: &str,
) -> boss_protocol::WorkerProposal {
    let pr_head_sha: Option<String> = db
        .connect()
        .unwrap()
        .query_row("SELECT pr_head_sha FROM tasks WHERE id = ?1", [design_task_id], |row| {
            row.get(0)
        })
        .unwrap_or(None);
    let payload = ProjectPlanProposalPayload {
        design_task_id: design_task_id.to_owned(),
        submitted_execution_id: execution_id.to_owned(),
        pr_url: Some("https://github.com/o/r/pull/7".to_owned()),
        pr_head_sha: pr_head_sha.or_else(|| Some("head-1".to_owned())),
        plan: plan.clone(),
        continues: vec![],
    };
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &db.get_execution(execution_id).unwrap().work_item_id,
            kind: ProposalKind::ProjectPlan,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: key,
        },
        ProposalApplyFlags::default().with_background_coordinator(true),
    )
    .unwrap()
    .unwrap()
    .proposal
}

fn submit_run_done_delivered(db: &WorkDb, execution_id: &str, key: &str) -> boss_protocol::WorkerProposal {
    let payload = serde_json::json!({
        "outcome": "delivered",
        "summary": "Design ready",
    });
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &db.get_execution(execution_id).unwrap().work_item_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload.to_string(),
            idempotency_key: key,
        },
        ProposalApplyFlags::default().with_background_coordinator(true),
    )
    .unwrap()
    .unwrap()
    .proposal
}

fn claim_review_event(db: &WorkDb, design_task_id: &str) -> crate::gatekeeper_guard::GatekeeperBinding {
    let event = db
        .get_active_gatekeeper_event_for_item(design_task_id)
        .unwrap()
        .expect("expected active project_plan_review event");
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::ProjectPlanReview);
    db.mark_gatekeeper_event_evaluating(&event.id, Some("tok-bg"))
        .unwrap()
        .expect("expected claim");
    crate::gatekeeper_guard::GatekeeperBinding {
        event_id: event.id,
        spawn_token: "tok-bg".to_owned(),
    }
}

fn review_outcome(decision: &str) -> boss_protocol::GatekeeperOutcome {
    boss_protocol::GatekeeperOutcome {
        situation: "Design worker submitted a validated project plan.".into(),
        decision: decision.into(),
        reason: "Checked capability boundaries, sizes, and repo leaseability.".into(),
        actions: vec!["Recorded editorial review verdict on stored plan.".into()],
    }
}

#[test]
fn editorial_review_approve_path_records_verdict_and_allows_design_delivery() {
    let (_dir, db, design, execution) = fixture();
    let proposal = submit_with_bg(&db, &design, &execution, &plan("Capability A"), "plan-1");
    assert_eq!(proposal.state, ProposalState::Applied);

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 1);
    assert!(stored.review.review_event_id.is_some());

    // Design worker cannot declare delivery while editorial review is pending.
    let blocked_done = submit_run_done_delivered(&db, &execution, "done-while-pending");
    assert_eq!(blocked_done.state, ProposalState::Rejected);
    assert!(
        blocked_done
            .decision_reason
            .as_deref()
            .is_some_and(|r| r.contains("awaiting background coordinator editorial review")),
        "{:?}",
        blocked_done.decision_reason
    );

    let binding = claim_review_event(&db, &design);
    let detail = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Approve the plan."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        )
        .unwrap();
    assert_eq!(detail.event.state, GatekeeperEventState::Resolved);
    assert_eq!(
        detail.event.disposition,
        Some(boss_protocol::GatekeeperDisposition::Answered)
    );
    let resolve_action = detail
        .actions
        .iter()
        .find(|action| action.action_kind == GatekeeperActionKind::ResolveEvent)
        .expect("plan review must record its resolution action");
    let audit: serde_json::Value = serde_json::from_str(&resolve_action.detail_json).unwrap();
    assert_eq!(audit["outcome"]["decision"], "Approved plan (round 1 of 3)");
    assert_eq!(
        audit["outcome"]["situation"],
        "Design worker submitted a validated project plan."
    );
    assert_eq!(
        audit["outcome"]["reason"],
        "Checked capability boundaries, sizes, and repo leaseability."
    );
    assert_eq!(
        audit["outcome"]["actions"],
        serde_json::json!(["Recorded editorial review verdict on stored plan."])
    );
    assert_eq!(
        detail.event.decision_summary.as_deref(),
        Some(
            "Approved plan (round 1 of 3) — Checked capability boundaries, sizes, and repo leaseability.\n\
             Situation: Design worker submitted a validated project plan.\n\
             Actions:\n\
             - Recorded editorial review verdict on stored plan."
        )
    );

    let approved = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(approved.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(approved.review.verdict, Some(ProjectPlanReviewVerdict::Approve));
    assert_eq!(approved.review.reviewed_by.as_deref(), Some("bg_coordinator"));
    assert_eq!(approved.review.history.len(), 1);
    assert!(approved.review.findings.is_empty());

    let allowed_done = submit_run_done_delivered(&db, &execution, "done-after-approve");
    assert_eq!(allowed_done.state, ProposalState::Applied);
}

#[test]
fn editorial_review_approval_restarts_the_report_allowance() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Capability A"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.use_up_run_reports_for_test(&execution).unwrap();
    assert!(db.proposal_limit_reached(&execution, ProposalKind::RunDone).unwrap());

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

    assert!(!db.proposal_limit_reached(&execution, ProposalKind::RunDone).unwrap());
    assert_eq!(
        submit_run_done_delivered(&db, &execution, "done-after-approve").state,
        ProposalState::Applied
    );
}

#[test]
fn editorial_review_merge_signoff_restarts_the_report_allowance() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Capability A"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.use_up_run_reports_for_test(&execution).unwrap();
    assert!(db.proposal_limit_reached(&execution, ProposalKind::RunDone).unwrap());

    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Defer size signoff to Merge."),
        GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: Some("One bounded unit.".to_owned()),
            scope_decisions: vec![],
        },
    )
    .unwrap();

    let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::AwaitingMergeApproval);
    assert!(!db.proposal_limit_reached(&execution, ProposalKind::RunDone).unwrap());
    assert_eq!(
        submit_run_done_delivered(&db, &execution, "done-after-merge-signoff").state,
        ProposalState::Applied
    );
}

#[test]
fn editorial_review_findings_returned_and_resubmission_re_reviewed() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Layer-only row"), "plan-r1");
    let binding_r1 = claim_review_event(&db, &design);
    let detail_r1 = db
        .resolve_structured_gatekeeper_event(
            &binding_r1,
            &review_outcome("Return findings for revision."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec![
                    "Split along capability boundaries instead of file layers.".into(),
                    "Remove speculative deferred entry not requested by the design.".into(),
                ],
                question: None,
            },
        )
        .unwrap();
    assert_eq!(
        detail_r1.event.disposition,
        Some(boss_protocol::GatekeeperDisposition::PushedBack)
    );
    let audit: serde_json::Value = serde_json::from_str(&detail_r1.actions[0].detail_json).unwrap();
    assert_eq!(audit["outcome"]["decision"], "Requested plan changes (round 1 of 3)");

    let after_r1 = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after_r1.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert_eq!(after_r1.review.round, 1);
    assert_eq!(after_r1.review.findings.len(), 2);

    // Delivery stays blocked while findings are unresolved.
    let blocked_done = submit_run_done_delivered(&db, &execution, "done-with-findings");
    assert_eq!(blocked_done.state, ProposalState::Rejected);
    assert!(
        blocked_done
            .decision_reason
            .as_deref()
            .is_some_and(|r| r.contains("Split along capability boundaries")),
        "{:?}",
        blocked_done.decision_reason
    );

    // Resubmit revised plan -> round 2 queued with round 1 history preserved.
    let resub = submit_with_bg(&db, &design, &execution, &plan("Capability slice"), "plan-r2");
    assert_eq!(resub.state, ProposalState::Applied);
    let pending_r2 = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(pending_r2.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(pending_r2.review.round, 2);
    assert_eq!(pending_r2.review.history.len(), 1);
    assert!(pending_r2.review.findings.is_empty());

    let event_r2 = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    let payload_r2: serde_json::Value = serde_json::from_str(&event_r2.original_payload_json).unwrap();
    assert_eq!(payload_r2["review_round"], 2);
    assert_eq!(payload_r2["prior_rounds"].as_array().unwrap().len(), 1);

    let binding_r2 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding_r2,
        &review_outcome("Approve revised plan."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve,
            findings: vec![],
            question: None,
        },
    )
    .unwrap();
    let approved = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(approved.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(approved.review.round, 2);
    assert_eq!(approved.review.history.len(), 2);
}

#[test]
fn editorial_review_round_cap_escalates_to_owner_and_answers_resolve_it() {
    let (_dir, db, design, execution) = fixture();
    let payload = boss_protocol::DesignQuestionProposalPayload {
        question_type: "yes_no".into(),
        prompt: "Use a flag?".into(),
        heading: "rollout".into(),
        recommendation: "Yes.".into(),
        choices: vec![],
    };
    db.submit_worker_proposal(crate::SubmitWorkerProposalInput {
        execution_id: &execution,
        work_item_id: &design,
        kind: ProposalKind::DesignQuestion,
        payload_json: &serde_json::to_string(&payload).unwrap(),
        idempotency_key: "design-question",
    })
    .unwrap()
    .unwrap();
    assert!(!crate::gatekeeper::has_open_worker_card(&db.connect().unwrap(), &design).unwrap());
    db.set_project_plan_convergence_review(false).unwrap();
    for round in 1..=DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            &db,
            &design,
            &execution,
            &plan(&format!("Attempt {round}")),
            &format!("plan-{round}"),
        );
        let binding = claim_review_event(&db, &design);
        let detail = db
            .resolve_structured_gatekeeper_event(
                &binding,
                &review_outcome(&format!("Findings on round {round}.")),
                GatekeeperResolution::ProjectPlanReview {
                    verdict: ProjectPlanReviewVerdict::RequestChanges,
                    findings: vec![format!("Round {round} still bundles two subsystems.")],
                    question: None,
                },
            )
            .unwrap();
        let stored = db.project_plan_for_design_task(&design).unwrap().unwrap();
        if round < DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
            assert_eq!(stored.review.status, ProjectPlanReviewStatus::ChangesRequested);
            assert!(stored.review.escalation_question_id.is_none());
        } else {
            assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
            assert_eq!(
                detail.event.disposition,
                Some(boss_protocol::GatekeeperDisposition::RaisedCard)
            );
            let audit: serde_json::Value = serde_json::from_str(&detail.actions[0].detail_json).unwrap();
            assert_eq!(
                audit["outcome"]["decision"],
                format!(
                    "Escalated plan (round {DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS} of {DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS})"
                )
            );
            let qid = stored
                .review
                .escalation_question_id
                .as_deref()
                .expect("cap hit must raise owner decision card");
            let questions = db.list_operator_questions(&design).unwrap();
            let open_q = questions.iter().find(|q| q.question.id == qid).unwrap();
            assert_eq!(open_q.status, boss_protocol::OperatorQuestionStatus::Open);
            boss_protocol::validate_gatekeeper_card(&boss_protocol::OperatorQuestion {
                text: open_q.question.text.clone(),
                explanation: open_q.question.explanation.clone(),
                answer_type: open_q.question.answer_type.clone(),
            })
            .expect("synthesized escalation card must satisfy card contract");
        }
    }

    // Delivery is refused while escalated.
    let blocked_done = submit_run_done_delivered(&db, &execution, "done-while-escalated");
    assert_eq!(blocked_done.state, ProposalState::Rejected);

    // Owner approves as-is -> plan becomes Approved by human.
    let qid = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    db.answer_operator_question_from(
        &qid,
        boss_protocol::OperatorAnswer::YesNo { value: true },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    let after_yes = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after_yes.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(after_yes.review.reviewed_by.as_deref(), Some("human"));
    assert!(after_yes.review.escalation_question_id.is_none());
    let allowed_done = submit_run_done_delivered(&db, &execution, "done-after-owner-yes");
    assert_eq!(allowed_done.state, ProposalState::Applied);
}

#[test]
fn editorial_review_owner_no_resets_round_cap_and_returns_findings() {
    let (_dir, db, design, execution) = fixture();
    db.set_project_plan_convergence_review(false).unwrap();
    for round in 1..=DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS {
        submit_with_bg(
            &db,
            &design,
            &execution,
            &plan(&format!("Try {round}")),
            &format!("p-{round}"),
        );
        let binding = claim_review_event(&db, &design);
        db.resolve_structured_gatekeeper_event(
            &binding,
            &review_outcome("Still bundled."),
            GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Separate API protocol row from storage row.".into()],
                question: None,
            },
        )
        .unwrap();
    }
    let qid = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    db.answer_operator_question_from(
        &qid,
        boss_protocol::OperatorAnswer::YesNo { value: false },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    let after_no = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after_no.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert_eq!(after_no.review.round, 0);
    assert!(
        task(&db, &design)
            .description
            .contains("Separate API protocol row from storage row.")
    );
    // Fresh resubmission starts a new round 1.
    submit_with_bg(&db, &design, &execution, &plan("Split cleanly"), "p-fresh");
    let fresh = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(fresh.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(fresh.review.round, 1);
}

#[test]
fn editorial_review_forbids_creating_tasks_or_mutating_design_item() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Unit A"), "plan-1");
    let binding = claim_review_event(&db, &design);
    let owner = task(&db, &design);
    let create_err = db
        .apply_gatekeeper_mutation(
            &binding,
            boss_protocol::FrontendRequest::CreateTask {
                input: boss_protocol::CreateTaskInput::builder()
                    .product_id(owner.product_id)
                    .project_id(owner.project_id.unwrap())
                    .name("Model-generated task")
                    .build(),
            },
            |_| false,
        )
        .err()
        .expect("project_plan_review must refuse creating tasks");
    assert!(
        create_err
            .downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .is_some(),
        "expected GatekeeperError, got {create_err:#}"
    );
    let patch_err = db
        .apply_gatekeeper_mutation(
            &binding,
            boss_protocol::FrontendRequest::UpdateWorkItem {
                id: design.clone(),
                patch: Box::new(boss_protocol::WorkItemPatch::builder().description("Rewritten").build()),
            },
            |_| false,
        )
        .err()
        .expect("project_plan_review must refuse mutating the design item");
    assert!(
        patch_err
            .downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
            .is_some(),
        "expected GatekeeperError, got {patch_err:#}"
    );
}

#[test]
fn resubmit_while_escalated_is_rejected_and_preserves_open_card() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Initial"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Need owner call on scope."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Scope trade-off needs owner approval.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Accept the wider scope?".into(),
                explanation: "Context:\nThe plan includes an extra migration.\nYes:\nApprove the plan as-is.\nNo:\nReturn it to the design worker for a smaller split.\nRecommendation:\nI recommend No because the smaller split is safer.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();

    let escalated = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(escalated.review.status, ProjectPlanReviewStatus::Escalated);
    let qid = escalated.review.escalation_question_id.clone().unwrap();

    let rejected = submit_with_bg(&db, &design, &execution, &plan("Sneaky replacement"), "plan-2");
    assert_eq!(rejected.state, ProposalState::Rejected);
    assert!(
        rejected
            .decision_reason
            .as_deref()
            .unwrap_or_default()
            .contains("escalated"),
        "unexpected reason: {:?}",
        rejected.decision_reason
    );

    let still_escalated = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(still_escalated.review.status, ProjectPlanReviewStatus::Escalated);
    assert_eq!(
        still_escalated.review.escalation_question_id.as_deref(),
        Some(qid.as_str())
    );
    assert_eq!(still_escalated.plan, plan("Initial"));
}

#[test]
fn passthrough_clears_review_event_id_and_unblocks_delivery_when_flag_turned_off() {
    let (_dir, db, design, execution) = fixture();
    submit_with_bg(&db, &design, &execution, &plan("Unit A"), "plan-1");
    let event = db.get_active_gatekeeper_event_for_item(&design).unwrap().unwrap();
    let stored_before = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(stored_before.review.review_event_id.as_deref(), Some(event.id.as_str()));

    // Kill switch turns flag off -> event promoted to passthrough.
    db.promote_gatekeeper_event_passthrough(&event.id, boss_protocol::GatekeeperDisposition::PassthroughUnavailable)
        .unwrap();
    let stored_after = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert!(
        stored_after.review.review_event_id.is_none(),
        "passthrough must clear review_event_id"
    );

    // Delivery with background_coordinator OFF must now succeed.
    let payload = serde_json::json!({
        "outcome": "delivered",
        "summary": "Design PR ready",
    });
    let proposal = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution,
                work_item_id: &design,
                kind: ProposalKind::RunDone,
                payload_json: &payload.to_string(),
                idempotency_key: "done-after-kill-switch",
            },
            ProposalApplyFlags::default().with_background_coordinator(false),
        )
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(proposal.state, ProposalState::Applied);
}

#[test]
fn finding_less_escalate_no_preserves_summary_and_dismissal_clears_escalated_state() {
    let (_dir, db, design, execution) = fixture();
    // Mark execution terminal so owner No transitions task to todo.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution],
        )
        .unwrap();

    submit_with_bg(&db, &design, &execution, &plan("Try 1"), "plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Need owner judgement on bundling auth and billing."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec![],
            question: Some(Box::new(OperatorQuestion {
                text: "Keep auth and billing bundled?".into(),
                explanation: "Context:\nAuth and billing are in one row.\nYes:\nApprove as-is.\nNo:\nAsk worker to split them.\nRecommendation:\nI recommend No because separate PRs are easier to review.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();

    let qid = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    db.answer_operator_question_from(
        &qid,
        boss_protocol::OperatorAnswer::YesNo { value: false },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    let after_no = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after_no.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert!(
        after_no
            .review
            .summary
            .as_deref()
            .unwrap_or_default()
            .contains("Need owner judgement on bundling auth and billing."),
        "prior summary must be preserved: {:?}",
        after_no.review.summary
    );
    assert!(
        task(&db, &design)
            .description
            .contains("Need owner judgement on bundling auth and billing."),
        "prior summary must be appended to owning task description"
    );

    // Now escalate again and dismiss the card -> plan must leave escalated state cleanly.
    submit_with_bg(&db, &design, &execution, &plan("Try 2"), "plan-2");
    let binding2 = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding2,
        &review_outcome("Second escalation summary."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec![],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve second try?".into(),
                explanation: "Context:\nSecond try.\nYes:\nApprove.\nNo:\nRevise.\nRecommendation:\nI recommend No."
                    .into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    let qid2 = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    db.dismiss_operator_question_from(&design, Some(&qid2), Some("defer for now"), "human", None)
        .unwrap();
    let after_dismiss = db.project_plan_for_design_task(&design).unwrap().unwrap();
    assert_eq!(after_dismiss.review.status, ProjectPlanReviewStatus::ChangesRequested);
    assert!(after_dismiss.review.escalation_question_id.is_none());
    assert!(
        after_dismiss
            .review
            .summary
            .as_deref()
            .unwrap_or_default()
            .contains("defer for now")
    );
}

#[test]
fn design_revision_escalation_holds_revision_not_parent_and_keeps_live_worker_active() {
    let (_dir, db, design, _execution) = fixture();
    // Parent design is already in_review.
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&design])
        .unwrap();
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(task(&db, &design).product_id)
                .project_id(task(&db, &design).project_id.unwrap())
                .name("Revise design plan")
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
    let rev_exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    let ctx = db.project_plan_validation_context(&rev_exec.id).unwrap();
    assert_eq!(ctx.design_task_id, design);

    submit_with_bg(&db, &design, &rev_exec.id, &plan("Rev plan"), "rev-plan-1");
    let binding = claim_review_event(&db, &design);
    db.resolve_structured_gatekeeper_event(
        &binding,
        &review_outcome("Revision plan needs owner call."),
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Escalate,
            findings: vec!["Split transport from CLI.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve revision plan?".into(),
                explanation: "Context:\nRevision bundled transport and CLI.\nYes:\nApprove.\nNo:\nReturn to revision worker.\nRecommendation:\nI recommend No.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();

    // Parent design stays in_review; revision is blocked on the card.
    assert_eq!(task(&db, &design).status, TaskStatus::InReview);
    assert_eq!(task(&db, &revision.id).status, TaskStatus::Blocked);
    let qid = db
        .project_plan_for_design_task(&design)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();

    // Owner answers No while revision execution is still running ->
    // revision returns to `active` (for live probing) and receives findings,
    // while parent design description and status remain untouched.
    db.answer_operator_question_from(
        &qid,
        boss_protocol::OperatorAnswer::YesNo { value: false },
        db.pr_state_checker.as_ref(),
        "human",
        None,
        false,
    )
    .unwrap();
    assert_eq!(task(&db, &design).status, TaskStatus::InReview);
    assert!(!task(&db, &design).description.contains("Split transport from CLI."));
    assert_eq!(task(&db, &revision.id).status, TaskStatus::Active);
    assert!(
        task(&db, &revision.id)
            .description
            .contains("Split transport from CLI.")
    );
}

mod review_lifecycle_tests;

mod completion_tests;

mod keep_approved_tests;

mod correction_tests;

mod submission_gate_tests;

mod convergence_tests;
mod owner_decision_tests;

mod repository_tests;

/// Plan review, not the worker, decides how many reports a design run makes.
/// More than eight engine-requested rounds, including two owner send-backs,
/// must still end in an accepted report, with one report per round.
#[test]
fn engine_requested_rounds_do_not_use_up_the_report_allowance() {
    let (_dir, db, design, execution) = fixture();
    let review = |n: usize, verdict| {
        let binding = claim_review_event(&db, &design);
        let findings = match verdict {
            ProjectPlanReviewVerdict::RequestChanges => vec![format!("Finding {n}.")],
            _ => vec![],
        };
        let current = db.project_plan_for_design_task(&design).unwrap().unwrap();
        let resolution = if verdict == ProjectPlanReviewVerdict::RequestChanges
            && current.review.round >= DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS
        {
            GatekeeperResolution::ProjectPlanConvergenceEscalation {
                assessment: boss_protocol::ProjectPlanConvergence {
                    trend: "The current finding remains unresolved.".into(),
                    cause: "The plan still lacks the requested implementation detail.".into(),
                    cost_assessment: "Another revision can supply the missing detail without expanding scope.".into(),
                    simpler_approach: None,
                    no_simpler_approach: Some(
                        "The existing approach is already minimal; clarify its implementation.".into(),
                    ),
                    summary: Some(boss_protocol::ProjectPlanConvergenceSummary {
                        cause: "The plan still lacks a requested detail.".into(),
                        approach: None,
                        gives_up: None,
                        no_simpler_approach: Some("The approach is already minimal.".into()),
                    }),
                },
                findings,
            }
        } else {
            GatekeeperResolution::ProjectPlanReview {
                verdict,
                findings,
                question: None,
            }
        };
        db.resolve_structured_gatekeeper_event(&binding, &review_outcome("Reviewed."), resolution)
            .unwrap();
    };
    let mut reports = 0;
    let mut round = 0;
    let mut send_backs = 0;
    for set in 0..3 {
        let rounds_in_set = if set < 2 {
            DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS
        } else {
            DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS - 1
        };
        for _ in 0..rounds_in_set {
            round += 1;
            submit_with_bg(
                &db,
                &design,
                &execution,
                &plan(&format!("Try {round}")),
                &format!("p-{round}"),
            );
            let done = submit_run_done_delivered(&db, &execution, &format!("done-{round}"));
            assert_eq!(done.state, ProposalState::Rejected, "round {round}: {done:?}");
            assert!(
                done.decision_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("still awaiting background coordinator editorial review")),
                "round {round}: {done:?}"
            );
            reports += 1;
            review(round, ProjectPlanReviewVerdict::RequestChanges);
        }
        if set < 2 {
            let question = db
                .project_plan_for_design_task(&design)
                .unwrap()
                .unwrap()
                .review
                .escalation_question_id
                .unwrap();
            db.answer_operator_question_from(
                &question,
                boss_protocol::OperatorAnswer::MultipleChoice {
                    value: boss_plan_review::SEND_BACK.into(),
                },
                db.pr_state_checker.as_ref(),
                "human",
                None,
                false,
            )
            .unwrap();
            send_backs += 1;
        }
    }
    assert_eq!(send_backs, 2);

    round += 1;
    submit_with_bg(&db, &design, &execution, &plan("Final"), "p-final");
    review(round, ProjectPlanReviewVerdict::Approve);
    let accepted = submit_run_done_delivered(&db, &execution, "done-final");
    reports += 1;
    assert_eq!(accepted.state, ProposalState::Applied, "{accepted:?}");
    assert!(
        round > boss_protocol::PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
        "rounds={round}"
    );
    assert!(
        reports > boss_protocol::PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
        "reports={reports}"
    );
}
