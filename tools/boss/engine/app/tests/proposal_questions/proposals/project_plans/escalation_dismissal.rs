use super::delivery::{design_hook, wait_for_pane_paste};
use super::*;

#[tokio::test]
async fn idle_design_worker_receives_escalation_dismissal() {
    escalation_dismissal(false, false).await;
}

#[tokio::test]
async fn escalation_dismissal_delivery_flag_off_preserves_wait_without_probe() {
    escalation_dismissal(true, false).await;
}

#[tokio::test]
async fn retry_old_escalation_dismissal_preserves_new_card_and_wait() {
    escalation_dismissal(false, true).await;
}

async fn escalation_dismissal(flag_off: bool, retry_old_card: bool) {
    use boss_engine_app_fixtures::{dispatch_worker_event_fanout, proposal_probes};
    use boss_protocol::{
        GatekeeperOutcome, GatekeeperResolution, OperatorAnswerType, OperatorQuestion, ProjectPlanReviewVerdict,
        WorkerEvent,
    };
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let fx = design_doc_read::published_design_fixture();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    let slot = fx
        .server_state
        .worker_registry
        .slot_for_run(&fx.execution_id)
        .unwrap_or(1);
    let runner =
        proposal_probes::install_live_tmux_delivery(&fx.server_state, &fx.execution_id, slot, "boss-plan-dismiss");

    submitted(submit(&fx, ProposalKind::ProjectPlan, project_plan_payload()).await);
    let ev = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&ev.id, Some("bg-tok"))
        .unwrap();
    let bg_pid: libc::pid_t = 99_975;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: ev.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: ev.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Needs owner.".into(),
                decision: "Escalate.".into(),
                reason: "Owner call.".into(),
                actions: vec!["Raised owner card.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanReview {
                verdict: ProjectPlanReviewVerdict::Escalate,
                findings: vec![],
                question: Some(Box::new(OperatorQuestion {
                    text: "Approve bundled scope?".into(),
                    explanation: "Context:\nNeeds owner call.\nYes:\nApprove.\nNo:\nRevise.\nRecommendation:\nNo."
                        .into(),
                    answer_type: OperatorAnswerType::YesNo,
                })),
            },
        },
    )
    .await;

    // End the turn first so the worker is idle. Stop also delivers the
    // queued escalation notice; confirm that parked write so the delivery
    // slot is free when the owner dismisses the card.
    dispatch_worker_event_fanout(
        &fx.server_state,
        &design_hook(
            &fx.execution_id,
            WorkerEvent::Stop {
                session_id: "sess-1".into(),
                stop_reason: boss_protocol::StopReason::Completed,
                stop_hook_active: false,
            },
            1,
        ),
    )
    .await;
    let escalated = wait_for_pane_paste(&runner, "escalated your submitted project plan").await;
    dispatch_worker_event_fanout(
        &fx.server_state,
        &design_hook(
            &fx.execution_id,
            WorkerEvent::UserPromptSubmit {
                session_id: "sess-1".into(),
                prompt: escalated,
            },
            2,
        ),
    )
    .await;
    dispatch_worker_event_fanout(
        &fx.server_state,
        &design_hook(
            &fx.execution_id,
            WorkerEvent::Stop {
                session_id: "sess-1".into(),
                stop_reason: boss_protocol::StopReason::Completed,
                stop_hook_active: false,
            },
            3,
        ),
    )
    .await;

    let qid = fx
        .server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .unwrap();
    submitted(
        submit(
            &fx,
            ProposalKind::Wait,
            json!({"reason": "waiting on owner", "duration_secs": 1800}),
        )
        .await,
    );
    if flag_off {
        fx.server_state
            .feature_flags
            .set(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG, false)
            .unwrap();
    }
    let writes_before = runner.text_writes();
    let probes_before = fx.server_state.pending_probe_count(&fx.execution_id);
    let dismiss_reply = call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::DismissOperatorQuestion {
            id: qid.clone(),
            question_id: None,
            note: Some("defer for now".into()),
        },
    )
    .await;
    assert!(
        matches!(dismiss_reply, FrontendEvent::WorkItemUpdated { .. }),
        "{dismiss_reply:?}"
    );
    if flag_off {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runner.text_writes(), writes_before);
        assert_eq!(fx.server_state.pending_probe_count(&fx.execution_id), probes_before);
        assert!(
            fx.server_state
                .wait_registry
                .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
                .is_some()
        );
        return;
    }
    assert!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_none()
    );
    let delivered = wait_for_pane_paste(&runner, "dismissed the escalation card").await;
    assert!(delivered.contains("[project-plan-review]"), "{delivered}");
    assert!(delivered.contains("defer for now"), "{delivered}");
    assert!(delivered.contains("changes-requested"), "{delivered}");
    assert!(delivered.contains("do not resubmit"), "{delivered}");
    assert!(
        delivered.contains("until the owner explicitly starts it"),
        "{delivered}"
    );
    let task = question_task(&fx.server_state, &fx.work_item_id);
    assert_eq!(task.blocked_reason.as_deref(), Some("question_dismissed"));
    assert!(!task.autostart);

    if retry_old_card {
        // A later explicit start and changed-plan submission can raise a new card.
        // The same entries rebind the stored review and do not queue another round.
        let mut changed = project_plan_payload();
        changed["entries"][0]["title"] = json!("Storage split");
        submitted(submit(&fx, ProposalKind::ProjectPlan, changed).await);
        let ev = fx
            .server_state
            .work_db
            .get_active_gatekeeper_event_for_item(&fx.work_item_id)
            .unwrap()
            .unwrap();
        fx.server_state
            .work_db
            .mark_gatekeeper_event_evaluating(&ev.id, Some("bg-tok"))
            .unwrap();
        let bg_pid: libc::pid_t = 99_975;
        fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
        fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
            event_id: ev.id.clone(),
            spawn_token: "bg-tok".into(),
        }));
        call_plan_verb(
            &fx.server_state,
            Some(bg_pid),
            FrontendRequest::ResolveGatekeeperEvent {
                event_id: ev.id.clone(),
                outcome: GatekeeperOutcome {
                    situation: "Needs owner.".into(),
                    decision: "Escalate.".into(),
                    reason: "Owner call.".into(),
                    actions: vec!["Raised owner card.".into()],
                },
                resolution: GatekeeperResolution::ProjectPlanReview {
                    verdict: ProjectPlanReviewVerdict::Escalate,
                    findings: vec![],
                    question: Some(Box::new(OperatorQuestion {
                        text: "Approve bundled scope?".into(),
                        explanation: "Context:\nNeeds owner call.\nYes:\nApprove.\nNo:\nRevise.\nRecommendation:\nNo."
                            .into(),
                        answer_type: OperatorAnswerType::YesNo,
                    })),
                },
            },
        )
        .await;

        let new_card = fx
            .server_state
            .work_db
            .project_plan_for_design_task(&fx.work_item_id)
            .unwrap()
            .unwrap()
            .review
            .escalation_question_id
            .unwrap();
        assert_ne!(new_card, qid);
        submitted(
            submit(
                &fx,
                ProposalKind::Wait,
                json!({"reason": "waiting on new card", "duration_secs": 1800}),
            )
            .await,
        );
        let writes = runner.text_writes();
        let probes = fx.server_state.pending_probe_count(&fx.execution_id);
        let reply = call_plan_verb(
            &fx.server_state,
            None,
            FrontendRequest::DismissOperatorQuestion {
                id: fx.work_item_id.clone(),
                question_id: Some(qid),
                note: Some("retry old dismissal".into()),
            },
        )
        .await;
        assert!(matches!(reply, FrontendEvent::WorkItemUpdated { .. }), "{reply:?}");
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        let stored = fx
            .server_state
            .work_db
            .project_plan_for_design_task(&fx.work_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.review.status, boss_protocol::ProjectPlanReviewStatus::Escalated);
        assert_eq!(stored.review.escalation_question_id.as_deref(), Some(new_card.as_str()));
        assert!(
            fx.server_state
                .work_db
                .open_project_plan_escalation_for_target(&new_card)
                .unwrap()
                .is_some()
        );
        assert!(
            fx.server_state
                .wait_registry
                .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
                .is_some()
        );
        assert_eq!(fx.server_state.pending_probe_count(&fx.execution_id), probes);
        assert_eq!(runner.text_writes(), writes);
    }
}
