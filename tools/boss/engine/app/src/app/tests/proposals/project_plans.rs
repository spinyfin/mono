use super::*;

fn design_fixture() -> WorkerFixture {
    let fx = WorkerFixture::new_running();
    let db = &fx.server_state.work_db;
    let product_id = question_task(&fx.server_state, &fx.work_item_id).product_id;
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id,
            name: "Design project".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'design', project_id = ?2 WHERE id = ?1",
            rusqlite::params![fx.work_item_id, project.id],
        )
        .unwrap();
    fx
}

fn project_plan_payload() -> Value {
    json!({"entries": [{"title": "Storage", "kind": "project_task", "deliverables": ["Persist"],
        "likely_changed_files": ["src/storage.rs"], "estimated_changed_files": 1,
        "estimated_changed_lines": 100, "effort": "small", "reasoning": "One unit", "description": "Persist data"}],
        "notes": "One bounded storage change."})
}

#[tokio::test]
async fn project_plan_submission_applies_replacements_and_rejects_cycles_without_a_row() {
    let fx = design_fixture();
    let payload = project_plan_payload();
    let (first, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, payload.clone()).await);
    assert_eq!(first.state, ProposalState::Applied);
    let mut replacement = payload.clone();
    replacement["entries"][0]["description"] = json!("Updated storage");
    let (second, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, replacement).await);
    let (third, replayed) = submitted(submit(&fx, ProposalKind::ProjectPlan, payload.clone()).await);
    assert!(!replayed);
    assert_ne!(first.id, third.id);
    assert_eq!(third.state, ProposalState::Applied);
    assert_eq!(
        fx.server_state
            .work_db
            .find_worker_proposal(&second.id)
            .unwrap()
            .unwrap()
            .state,
        ProposalState::Superseded
    );
    let stored = fx
        .server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.plan.entries[0].description, "Persist data");
    let before = fx
        .server_state
        .work_db
        .list_worker_proposals_for_execution(&fx.execution_id, ProposalKind::ProjectPlan)
        .unwrap()
        .len();
    let mut cyclic = payload;
    cyclic["entries"].as_array_mut().unwrap().push(json!({"title": "CLI", "kind": "project_task", "deliverables": ["Wire"], "likely_changed_files": ["src/cli.rs"], "estimated_changed_files": 1, "estimated_changed_lines": 100, "effort": "small", "reasoning": "One unit", "description": "Wire CLI"}));
    cyclic["edges"] =
        json!([{"dependent": "Storage", "prerequisite": "CLI"}, {"dependent": "CLI", "prerequisite": "Storage"}]);
    match submit(&fx, ProposalKind::ProjectPlan, cyclic).await {
        FrontendEvent::ProposalRejected { error } => {
            assert_eq!(error.code, ProposalErrorCode::ValidationFailed);
            assert!(
                error
                    .field_errors
                    .iter()
                    .any(|e| e.message.contains("dependency cycle"))
            );
        }
        other => panic!("expected cycle rejection, got {other:?}"),
    }
    assert_eq!(
        fx.server_state
            .work_db
            .list_worker_proposals_for_execution(&fx.execution_id, ProposalKind::ProjectPlan)
            .unwrap()
            .len(),
        before
    );
}
