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
        r @ FrontendRequest::AnswerOperatorQuestion { .. } => {
            crate::app::work_items::handle_operator_question(ctx, r).await
        }
        r @ FrontendRequest::GetWorkerContext { .. } => crate::app::context::handle_get_worker_context(ctx, r).await,
        r @ FrontendRequest::SetFeatureFlag { .. } => crate::app::engine_meta::handle_set_feature_flag(ctx, r).await,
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

#[tokio::test]
async fn escalation_owner_answer_probes_live_worker_and_no_live_worker_requeues_findings() {
    use boss_protocol::{
        GatekeeperOutcome, GatekeeperResolution, OperatorAnswer, OperatorAnswerType, OperatorQuestion,
        ProjectPlanReviewStatus, ProjectPlanReviewVerdict, TaskStatus,
    };
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let fx = design_fixture();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 5);

    let payload = project_plan_payload();
    let (first, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, payload.clone()).await);
    assert_eq!(first.state, ProposalState::Applied);

    let event = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event.id, Some("bg-tok"))
        .unwrap();
    let bg_pid: libc::pid_t = 99_998;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "bg-tok".into(),
    }));

    // Escalate to owner -> live worker gets an escalation notice probe.
    let esc_reply = call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Needs owner call.".into(),
                decision: "Escalate.".into(),
                reason: "Bundled deliverable trade-off.".into(),
                actions: vec!["Raised owner card.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Escalate,
                findings: vec!["Split API from storage.".into()],
                question: Some(Box::new(OperatorQuestion {
                    text: "Approve bundled plan?".into(),
                    explanation: "Context:\nAPI and storage are bundled.\nYes:\nApprove as-is.\nNo:\nReturn to design worker.\nRecommendation:\nI recommend No.".into(),
                    answer_type: OperatorAnswerType::YesNo,
                })),
            },
        },
    )
    .await;
    assert!(
        matches!(esc_reply, FrontendEvent::GatekeeperEvent { .. }),
        "{esc_reply:?}"
    );
    let esc_probe = fx
        .server_state
        .pop_pending_probe(&fx.execution_id)
        .expect("live worker should be notified of escalation");
    assert!(esc_probe.text.contains("escalated"));

    // Owner answers No via RPC while worker is still live -> task stays active and worker is probed.
    let qid = fx
        .server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    let ans_reply = call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::AnswerOperatorQuestion {
            id: qid,
            answer: OperatorAnswer::YesNo { value: false },
            suppress_start: false,
        },
    )
    .await;
    assert!(
        matches!(ans_reply, FrontendEvent::WorkItemUpdated { .. }),
        "{ans_reply:?}"
    );
    assert_eq!(
        question_task(&fx.server_state, &fx.work_item_id).status,
        TaskStatus::Active
    );
    let answer_probe = fx
        .server_state
        .pop_pending_probe(&fx.execution_id)
        .expect("live worker must receive owner decision probe");
    assert!(answer_probe.text.contains("Split API from storage."));

    // Worker resubmits while still live, then exits before editorial review
    // returns changes_requested -> work item is re-queued to todo with
    // autostart=true and findings appended.
    let (second, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, payload).await);
    assert_eq!(second.state, ProposalState::Applied);
    fx.server_state
        .worker_registry
        .take_worker_pane_for_run(&fx.execution_id);
    let event2 = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event2.id, Some("bg-tok"))
        .unwrap();
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event2.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    let req_reply = call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event2.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Still bundled.".into(),
                decision: "Request changes.".into(),
                reason: "Needs split.".into(),
                actions: vec!["Returned findings.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Extract storage crate.".into()],
                question: None,
            },
        },
    )
    .await;
    assert!(
        matches!(req_reply, FrontendEvent::GatekeeperEvent { .. }),
        "{req_reply:?}"
    );
    let requeued = question_task(&fx.server_state, &fx.work_item_id);
    assert_eq!(requeued.status, TaskStatus::Todo);
    assert!(requeued.autostart);
    assert!(requeued.description.contains("Extract storage crate."));
    let stored = fx
        .server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::ChangesRequested);
}

#[tokio::test]
async fn waiting_design_worker_wakes_on_plan_review_resolution_and_sees_live_verdict_in_list_and_context() {
    use boss_protocol::{
        GatekeeperOutcome, GatekeeperResolution, ProbeDeliveryState, ProjectPlanReviewVerdict, StopReason,
        WorkerActivity, WorkerEvent,
    };
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let fx = design_fixture();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();

    // Register the worker slot and live worker state, submit plan, declare wait, and park at Stop.
    let slot_id = 6;
    fx.server_state
        .worker_registry
        .register_run_slot(&fx.execution_id, slot_id);
    fx.server_state.live_worker_states.register_spawn(
        slot_id,
        fx.execution_id.clone(),
        "claude-opus-5-5",
        4242,
        Some(boss_protocol::WorkItemBinding {
            work_item_id: fx.work_item_id.clone(),
            work_item_name: "Design".into(),
            execution_id: fx.execution_id.clone(),
        }),
    );
    fx.server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "s1".into(),
            tool_name: "Bash".into(),
            tool_input: json!({"command": "boss propose project-plan"}),
        },
    );

    let payload = project_plan_payload();
    let (first, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, payload.clone()).await);
    assert_eq!(first.state, ProposalState::Applied);

    let (wait_prop, _) = submitted(
        submit(
            &fx,
            ProposalKind::Wait,
            json!({"reason": "waiting on plan editorial review", "duration_secs": 1800}),
        )
        .await,
    );
    assert_eq!(wait_prop.state, ProposalState::Applied);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(
        fx.server_state.wait_registry.active(&fx.execution_id, now).is_some(),
        "declared wait should be active before editorial review resolves"
    );

    // Worker finishes its turn and parks under its declared wait (`WaitingOnWork`).
    fx.server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::PostToolUse {
            session_id: "s1".into(),
            tool_name: "Bash".into(),
            tool_input: json!({}),
            tool_response: json!({}),
        },
    );
    fx.server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::Stop {
            session_id: "s1".into(),
            stop_reason: StopReason::Completed,
            stop_hook_active: false,
        },
    );
    assert_eq!(
        fx.server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::WaitingOnWork
    );

    // Round 1 resolves with RequestChanges -> wait is released immediately, slot leaves WaitingOnWork,
    // probe carries findings, and ListProposals + GetWorkerContext show resolved findings.
    let event1 = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event1.id, Some("bg-tok"))
        .unwrap();
    let bg_pid: libc::pid_t = 99_991;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event1.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event1.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Submitted plan.".into(),
                decision: "Request changes.".into(),
                reason: "Needs capability split.".into(),
                actions: vec!["Returned findings.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::RequestChanges,
                findings: vec!["Split transport from storage.".into()],
                question: None,
            },
        },
    )
    .await;

    let now_after_r1 = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, now_after_r1)
            .is_none(),
        "editorial review resolution must cancel the worker's active declared wait"
    );
    assert_eq!(
        fx.server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Idle,
        "parked worker must transition out of WaitingOnWork as soon as review resolves"
    );

    let (_, listed_r1) = listed(
        call_with_peer(
            &fx.server_state,
            Some(fx.peer_pid),
            FrontendRequest::ListProposals {
                run_id: fx.execution_id.clone(),
                kind: Some(ProposalKind::ProjectPlan),
                state: None,
            },
        )
        .await,
    );
    let r1_reason = listed_r1[0].decision_reason.as_deref().unwrap_or_default();
    assert!(
        r1_reason.contains("editorial review requested changes (round 1/3)")
            && r1_reason.contains("Split transport from storage."),
        "boss propose --list must reflect resolved findings rather than stale 'queued': {r1_reason}"
    );

    // While worker is mid-turn (Working) revising and submitting round 2, an approval resolves:
    // the older still-queued round-1 probe is superseded (Dropped), the new approval probe stays
    // Queued while mid-turn (not prematurely buffered), and GetWorkerContext (`boss context`)
    // immediately shows the round-2 approval.
    fx.server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "s1".into(),
            tool_name: "Bash".into(),
            tool_input: json!({"command": "boss propose project-plan"}),
        },
    );
    let mut revised = payload;
    revised["entries"][0]["description"] = json!("Capability-split storage unit.");
    let (second, _) = submitted(submit(&fx, ProposalKind::ProjectPlan, revised).await);
    assert_eq!(second.state, ProposalState::Applied);

    let event2 = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event2.id, Some("bg-tok"))
        .unwrap();
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event2.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event2.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Revised plan.".into(),
                decision: "Approve.".into(),
                reason: "Clean capability split.".into(),
                actions: vec!["Approved.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        },
    )
    .await;

    // Only the latest approval probe remains queued (round 1's queued probe was superseded).
    assert_eq!(fx.server_state.pending_probe_count(&fx.execution_id), 1);
    let approval_probe = fx
        .server_state
        .pop_pending_probe(&fx.execution_id)
        .expect("latest approval probe must be queued for the worker");
    assert_eq!(
        fx.server_state.probe_lifecycle_state(&approval_probe.probe_id),
        Some(ProbeDeliveryState::Queued)
    );
    assert!(
        approval_probe
            .text
            .contains("approved your submitted project plan (round 2/3)"),
        "expected round 2 approval probe, got: {}",
        approval_probe.text
    );

    let ctx_reply = call_plan_verb(
        &fx.server_state,
        Some(fx.peer_pid),
        FrontendRequest::GetWorkerContext {
            run_id: fx.execution_id.clone(),
        },
    )
    .await;
    match ctx_reply {
        FrontendEvent::WorkerContextResult { bundle } => {
            let plan_prop = bundle
                .proposals
                .iter()
                .find(|p| p.id == second.id)
                .expect("GetWorkerContext must include the active project_plan proposal");
            let reason = plan_prop.decision_reason.as_deref().unwrap_or_default();
            assert!(
                reason.contains("editorial review approved (round 2/3)"),
                "boss context must expose live approval reason: {reason}"
            );
        }
        other => panic!("expected WorkerContextResult, got {other:?}"),
    }
}

#[tokio::test]
async fn undeliverable_plan_review_result_surfaces_stuck_run_instead_of_leaving_worker_idle() {
    use boss_protocol::{
        ExecutionStatus, GatekeeperOutcome, GatekeeperResolution, ProjectPlanReviewVerdict, TaskStatus,
    };
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    // Case A: probe is queued for a waiting worker, then delivery expires (`Undeliverable`).
    let fx = design_fixture();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 7);
    fx.server_state.live_worker_states.register_spawn(
        7,
        fx.execution_id.clone(),
        "claude-opus-5-5",
        4243,
        Some(boss_protocol::WorkItemBinding {
            work_item_id: fx.work_item_id.clone(),
            work_item_name: "Design".into(),
            execution_id: fx.execution_id.clone(),
        }),
    );

    submitted(submit(&fx, ProposalKind::ProjectPlan, project_plan_payload()).await);
    submitted(
        submit(
            &fx,
            ProposalKind::Wait,
            json!({"reason": "waiting on plan review", "duration_secs": 1800}),
        )
        .await,
    );
    let event = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event.id, Some("bg-tok"))
        .unwrap();
    let bg_pid: libc::pid_t = 99_992;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Submitted plan.".into(),
                decision: "Approve.".into(),
                reason: "Looks good.".into(),
                actions: vec!["Approved.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        },
    )
    .await;

    let probe = fx
        .server_state
        .pop_pending_probe(&fx.execution_id)
        .expect("approval probe queued");
    let probe_id = probe.probe_id.clone();
    fx.server_state.requeue_probe_front(fx.execution_id.clone(), probe);
    // Force deadline expiry on the queued plan-review probe.
    fx.server_state
        .expire_probe_after_operation(&fx.execution_id, &probe_id)
        .await;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let terminal = fx
                .server_state
                .work_db
                .get_execution(&fx.execution_id)
                .unwrap()
                .status
                .is_terminal();
            let has_stuck_attention = fx
                .server_state
                .work_db
                .list_attention_items(&fx.execution_id)
                .unwrap()
                .iter()
                .any(|item| item.title.contains("project-plan review result could not be delivered"));
            if terminal && has_stuck_attention {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(
        "undeliverable plan-review result must fail the stuck execution and file attention instead of leaving it idle",
    );

    let failed_exec = fx.server_state.work_db.get_execution(&fx.execution_id).unwrap();
    assert_eq!(failed_exec.status, ExecutionStatus::Failed);
    let blocked_task = question_task(&fx.server_state, &fx.work_item_id);
    assert_eq!(blocked_task.status, TaskStatus::Blocked);
    assert_eq!(blocked_task.blocked_reason.as_deref(), Some("worker_failed"));
    let attentions = fx.server_state.work_db.list_attention_items(&fx.execution_id).unwrap();
    assert!(
        attentions
            .iter()
            .any(|item| item.title.contains("project-plan review result could not be delivered")),
        "expected stuck-run attention item, got: {attentions:?}"
    );

    // Case B: live worker slot exists in live_worker_states, but pane routing in worker_registry is absent (`!probed`).
    let fx2 = design_fixture();
    fx2.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    submitted(submit(&fx2, ProposalKind::ProjectPlan, project_plan_payload()).await);
    fx2.server_state
        .worker_registry
        .take_worker_pane_for_run(&fx2.execution_id);
    assert!(
        fx2.server_state.live_worker_states.is_run_live(&fx2.execution_id),
        "live_worker_states still shows the run as live while its pane routing is absent"
    );
    let event2 = fx2
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx2.work_item_id)
        .unwrap()
        .unwrap();
    fx2.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event2.id, Some("bg-tok"))
        .unwrap();
    fx2.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx2.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event2.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    let reply2 = call_plan_verb(
        &fx2.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event2.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Submitted plan.".into(),
                decision: "Approve.".into(),
                reason: "Looks good.".into(),
                actions: vec!["Approved.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        },
    )
    .await;
    assert!(
        matches!(reply2, FrontendEvent::GatekeeperEvent { .. }),
        "Case B resolve failed: {reply2:?}"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let terminal = fx2
                .server_state
                .work_db
                .get_execution(&fx2.execution_id)
                .unwrap()
                .status
                .is_terminal();
            let has_stuck_attention = fx2
                .server_state
                .work_db
                .list_attention_items(&fx2.execution_id)
                .unwrap()
                .iter()
                .any(|item| item.title.contains("project-plan review result could not be delivered"));
            if terminal && has_stuck_attention {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unroutable live worker on plan-review approval must surface as a stuck run");
    assert_eq!(
        fx2.server_state
            .work_db
            .get_execution(&fx2.execution_id)
            .unwrap()
            .status,
        ExecutionStatus::Failed
    );
}

#[test]
fn kiro_pane_text_normalization_stabilizes_tabs_and_crlf_for_plan_review_probes() {
    use boss_engine_driver::AgentDriver;
    let kiro = boss_engine_driver::kiro::KiroDriver::default();
    let raw = "[project-plan-review] Editorial review findings:\r\n-\tSplit\tstorage\u{200B} crate\r\n";
    let prepared = kiro.prepare_pane_text(raw);
    assert!(!prepared.contains('\r'));
    assert!(!prepared.contains('\t'));
    assert!(!prepared.contains('\u{200B}'));
    assert_eq!(kiro.prepare_pane_text(&prepared).as_ref(), prepared.as_ref());
}

#[tokio::test]
async fn project_plan_review_delivery_kill_switch_off_restores_legacy_wait_and_resubmission_behavior() {
    use boss_protocol::{GatekeeperOutcome, GatekeeperResolution, ProjectPlanReviewStatus, ProjectPlanReviewVerdict};
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let fx = design_fixture();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG.into(),
            enabled: false,
            source: Some("test".into()),
        },
    )
    .await;
    assert!(!fx.server_state.work_db.project_plan_review_delivery_enabled().unwrap());
    fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 9);

    let payload = project_plan_payload();
    submitted(submit(&fx, ProposalKind::ProjectPlan, payload.clone()).await);
    submitted(
        submit(
            &fx,
            ProposalKind::Wait,
            json!({"reason": "waiting on plan review", "duration_secs": 1800}),
        )
        .await,
    );
    let event = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event.id, Some("bg-tok"))
        .unwrap();
    let bg_pid: libc::pid_t = 99_993;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Submitted plan.".into(),
                decision: "Approve.".into(),
                reason: "Approved.".into(),
                actions: vec!["Approved.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Approve,
                findings: vec![],
                question: None,
            },
        },
    )
    .await;

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(
        fx.server_state.wait_registry.active(&fx.execution_id, now).is_some(),
        "kill switch off must leave declared wait untouched"
    );

    // Unchanged resubmission with kill switch off re-opens round 1 pending review.
    submitted(submit(&fx, ProposalKind::ProjectPlan, payload).await);
    let stored = fx
        .server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Pending);
    assert_eq!(stored.review.round, 1);
}
