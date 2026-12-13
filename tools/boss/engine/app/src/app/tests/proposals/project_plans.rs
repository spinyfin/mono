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

async fn call_plan_verb(
    state: &Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    req: FrontendRequest,
) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, peer_pid);
    match req {
        r @ FrontendRequest::ResolveGatekeeperEvent { .. } => crate::app::gatekeeper::handle(ctx, r).await,
        r @ FrontendRequest::ListPlannerRuns { .. } => crate::app::planner_ops::handle_list_planner_runs(ctx, r).await,
        other => panic!("unexpected verb in project_plans test: {other:?}"),
    }
    let response = sink.next().await.expect("handler must send a response");
    sink.close();
    response.payload
}

#[tokio::test]
async fn editorial_review_delivers_findings_to_running_worker_and_exposes_verdict_via_rpc() {
    use boss_protocol::{GatekeeperOutcome, GatekeeperResolution, ProjectPlanReviewStatus, ProjectPlanReviewVerdict};
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let fx = design_fixture();
    let project_id = question_task(&fx.server_state, &fx.work_item_id)
        .project_id
        .expect("design task should belong to a project");
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();

    // Register a live slot so the running design worker can receive probe feedback.
    fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 4);

    let payload = project_plan_payload();
    let (first, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, payload.clone()).await);
    assert_eq!(first.state, ProposalState::Applied);

    let event = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .expect("project_plan_review event should be queued");
    assert_eq!(
        event.trigger_kind,
        boss_protocol::GatekeeperTriggerKind::ProjectPlanReview
    );

    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event.id, Some("bg-tok"))
        .unwrap();
    let bg_pid: libc::pid_t = 99_999;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "bg-tok".into(),
    }));

    // Background coordinator returns specific findings via ResolveGatekeeperEvent.
    let reply = call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Design worker submitted a 1-row storage plan.".into(),
                decision: "Return editorial findings.".into(),
                reason: "Size estimate and capability split need adjustment.".into(),
                actions: vec!["Recorded findings and notified running design worker.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Separate schema migration from service logic along capability lines.".into()],
                question: None,
            },
        },
    )
    .await;
    assert!(matches!(reply, FrontendEvent::GatekeeperEvent { .. }), "{reply:?}");

    // Findings must be queued onto the running design worker's probe queue.
    let queued_probe = fx
        .server_state
        .pop_pending_probe(&fx.execution_id)
        .expect("findings should be queued on the running design worker's probe queue");
    assert!(
        queued_probe.text.contains("[project-plan-review]"),
        "unexpected probe text: {}",
        queued_probe.text
    );
    assert!(
        queued_probe
            .text
            .contains("Separate schema migration from service logic along capability lines."),
        "probe text must carry the findings: {}",
        queued_probe.text
    );

    // ListPlannerRuns surfaces the stored plan's editorial review status and findings.
    let runs_reply = call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::ListPlannerRuns {
            project_id: project_id.clone(),
        },
    )
    .await;
    match runs_reply {
        FrontendEvent::PlannerRunsList {
            project_plan: Some(plan),
            ..
        } => {
            assert_eq!(plan.review.status, ProjectPlanReviewStatus::ChangesRequested);
            assert_eq!(plan.review.round, 1);
            assert_eq!(
                plan.review.findings,
                vec!["Separate schema migration from service logic along capability lines."]
            );
        }
        other => panic!("expected PlannerRunsList with project_plan, got {other:?}"),
    }

    // Background coordinator feed (GetGatekeeperDigest) records the review verdict.
    let digest = fx
        .server_state
        .work_db
        .gatekeeper_digest_filtered(None, Some(&fx.work_item_id), 10)
        .unwrap();
    assert!(digest.events.iter().any(|detail| {
        detail.event.id == event.id
            && detail.event.trigger_kind == boss_protocol::GatekeeperTriggerKind::ProjectPlanReview
            && detail.event.disposition == Some(boss_protocol::GatekeeperDisposition::PushedBack)
    }));

    // Worker revises and resubmits -> round 2 queued and approved.
    let mut revised = payload;
    revised["entries"][0]["description"] = json!("Revised capability-scoped storage slice.");
    let (second, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, revised).await);
    assert_eq!(second.state, ProposalState::Applied);

    let event2 = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .expect("resubmission must enqueue round 2 review");
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event2.id, Some("bg-tok"))
        .unwrap();
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event2.id.clone(),
        spawn_token: "bg-tok".into(),
    }));

    let reply2 = call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event2.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Design worker resubmitted revised plan.".into(),
                decision: "Approve the revised plan.".into(),
                reason: "All prior findings addressed.".into(),
                actions: vec!["Approved stored project plan.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        },
    )
    .await;
    assert!(matches!(reply2, FrontendEvent::GatekeeperEvent { .. }), "{reply2:?}");

    let approved = fx
        .server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(approved.review.status, ProjectPlanReviewStatus::Approved);
    assert_eq!(approved.review.round, 2);
    assert_eq!(approved.review.history.len(), 2);
}
