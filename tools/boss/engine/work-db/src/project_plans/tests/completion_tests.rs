use super::*;

fn finish(db: &WorkDb, execution: &str, outcome: &str, key: &str) -> boss_protocol::WorkerProposal {
    db.submit_worker_proposal(SubmitWorkerProposalInput {
        execution_id: execution,
        work_item_id: &db.get_execution(execution).unwrap().work_item_id,
        kind: ProposalKind::RunDone,
        payload_json: &serde_json::json!({"outcome": outcome, "summary": "Design reviewed"}).to_string(),
        idempotency_key: key,
    })
    .unwrap()
    .unwrap()
    .proposal
}

#[test]
fn successful_design_completion_requires_a_plan_and_can_retry_after_submission() {
    for outcome in ["delivered", "no_changes_needed"] {
        let (_dir, db, design, execution) = fixture();
        let rejected = finish(&db, &execution, outcome, "missing");
        assert_eq!(rejected.state, ProposalState::Rejected);
        let reason = rejected.decision_reason.unwrap();
        assert_eq!(
            reason.matches(boss_engine_worker_bin::WORKER_BOSS_INVOCATION).count(),
            2
        );
        assert!(!reason.contains("`boss propose"));
        assert_eq!(db.execution_run_done_outcome(&execution).unwrap(), None);
        assert_eq!(
            submit(&db, &design, &execution, &plan("Storage"), "plan").state,
            ProposalState::Applied
        );
        assert_eq!(finish(&db, &execution, outcome, "ready").state, ProposalState::Applied);
    }
}

#[test]
fn missing_plan_does_not_prevent_reporting_a_blocker() {
    let (_dir, db, _design, execution) = fixture();
    assert_eq!(
        finish(&db, &execution, "blocked", "blocked").state,
        ProposalState::Applied
    );
}

#[test]
fn postmortem_and_implementation_completion_do_not_require_a_plan() {
    for kind in ["design_postmortem", "project_task"] {
        let (_dir, db, design, execution) = fixture();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET kind = ?2 WHERE id = ?1", params![design, kind])
            .unwrap();
        assert_eq!(
            finish(&db, &execution, "delivered", "done").state,
            ProposalState::Applied
        );
    }
}

#[test]
fn reviewing_a_design_does_not_require_a_plan() {
    let (_dir, db, design, _execution) = fixture();
    let review = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(design)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    assert!(
        refuse_completion_without_plan(
            &db.connect().unwrap(),
            &review.id,
            boss_protocol::RunDoneOutcome::Delivered
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn design_revision_requires_its_own_parent_plan_not_another_designs() {
    let (_dir, db, design, execution) = fixture();
    let owner = task(&db, &design);
    let revision = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(owner.product_id.clone())
                .project_id(owner.project_id.clone().unwrap())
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
    let other_project = db
        .create_project(CreateProjectInput {
            product_id: owner.product_id,
            name: "Other design".into(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let other_design = db
        .list_tasks(&other_project.product_id, Some(&other_project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .unwrap();
    let other_execution = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(other_design.id.clone())
                .kind(ExecutionKind::ProjectDesign)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    assert_eq!(
        submit(&db, &other_design.id, &other_execution.id, &plan("Other"), "other").state,
        ProposalState::Applied
    );
    assert_eq!(
        finish(&db, &revision_execution.id, "delivered", "missing").state,
        ProposalState::Rejected
    );
    assert_eq!(
        submit(&db, &design, &execution, &plan("Original"), "original").state,
        ProposalState::Applied
    );
    assert_eq!(
        finish(&db, &revision_execution.id, "delivered", "ready").state,
        ProposalState::Applied
    );
}

#[test]
fn disabled_plan_gate_allows_successful_declarations_without_a_plan() {
    for outcome in ["delivered", "no_changes_needed"] {
        let (_dir, db, design, execution) = fixture();
        let proposal = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &execution,
                    work_item_id: &design,
                    kind: ProposalKind::RunDone,
                    payload_json: &serde_json::json!({"outcome": outcome, "summary": "Design complete"}).to_string(),
                    idempotency_key: "disabled-gate",
                },
                ProposalApplyFlags::builder().design_plan_completion_gate(false).build(),
            )
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(proposal.state, ProposalState::Applied);
    }
}

#[test]
fn disabled_plan_gate_allows_terminal_writes_without_a_plan() {
    for no_op in [false, true] {
        let (_dir, db, _design, execution) = fixture();
        let db = db.with_design_plan_completion_gate(false);
        db.require_project_plan_for_completion(&execution).unwrap();
        let completion = if no_op {
            db.record_worker_no_op_completion(&execution, "Already implemented", None)
        } else {
            db.record_worker_pr_completion(
                &execution,
                "https://github.com/spinyfin/mono/pull/826",
                None,
                None,
                WorkerPrCompletionTarget::InReview,
                None,
            )
        };
        assert!(completion.unwrap().is_some());
        assert!(db.get_execution(&execution).unwrap().status.is_terminal());
    }
}
