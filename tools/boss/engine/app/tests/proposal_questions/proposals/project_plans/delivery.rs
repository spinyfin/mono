use super::*;

#[tokio::test]
async fn undeliverable_plan_review_result_surfaces_stuck_run_instead_of_leaving_worker_idle() {
    use boss_protocol::{
        ExecutionStatus, GatekeeperOutcome, GatekeeperResolution, ProjectPlanReviewVerdict, TaskStatus,
    };
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    // Case A: probe is queued for a waiting worker, then delivery expires (`Undeliverable`).
    let fx = design_doc_read::published_design_fixture();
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
    design_doc_read::read_whole_design_doc(&fx, bg_pid, &event.id).await;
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

    for verdict in [
        ProjectPlanReviewVerdict::Approve,
        ProjectPlanReviewVerdict::RequestChanges,
    ] {
        // Case B: live worker slot exists in live_worker_states, but pane routing in worker_registry is absent (`!probed`).
        let fx2 = design_doc_read::published_design_fixture();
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
        design_doc_read::read_whole_design_doc(&fx2, bg_pid, &event2.id).await;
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
                    verdict,
                    findings: if verdict == ProjectPlanReviewVerdict::RequestChanges {
                        vec!["Extract storage crate.".into()]
                    } else {
                        vec![]
                    },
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

    let fx = design_doc_read::published_design_fixture();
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
    // Legacy resubmission also requires the independent approval-preservation switch off.
    call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::PROJECT_PLAN_KEEP_APPROVED_ENTRIES_FLAG.into(),
            enabled: false,
            source: Some("test".into()),
        },
    )
    .await;
    assert!(
        !fx.server_state
            .work_db
            .project_plan_keep_approved_entries_enabled()
            .unwrap()
    );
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
    design_doc_read::read_whole_design_doc(&fx, bg_pid, &event.id).await;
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

#[tokio::test]
async fn escalation_owner_answer_fails_unroutable_live_execution() {
    use boss_protocol::{
        GatekeeperOutcome, GatekeeperResolution, OperatorAnswer, OperatorAnswerType, OperatorQuestion,
        ProjectPlanReviewVerdict, TaskStatus,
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
    fx.server_state
        .worker_registry
        .take_worker_pane_for_run(&fx.execution_id);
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
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fx
            .server_state
            .work_db
            .get_execution(&fx.execution_id)
            .unwrap()
            .status
            .is_terminal()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fx.server_state.work_db.get_execution(&fx.execution_id).unwrap().status,
        boss_protocol::ExecutionStatus::Failed
    );
    assert_eq!(
        question_task(&fx.server_state, &fx.work_item_id).status,
        TaskStatus::Blocked
    );
}

#[tokio::test]
async fn pane_release_preserves_execution_with_queued_or_in_flight_review() {
    for in_flight in [false, true] {
        let fx = design_fixture();
        fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 7);
        fx.server_state
            .live_worker_states
            .set_activity_for_test(1, boss_protocol::WorkerActivity::Idle);
        let probe = fx
            .server_state
            .queue_project_plan_review_probe(fx.execution_id.clone(), "review".into());
        if in_flight {
            fx.server_state
                .try_reserve_probe_for_delivery(&fx.execution_id, None, 0)
                .unwrap();
            fx.server_state
                .set_probe_lifecycle(&probe, ProbeDeliveryState::Consumed);
        }
        fx.server_state.settle_probes_for_released_run(&fx.execution_id).await;
        let record = fx.server_state.probe_record(&probe).unwrap();
        assert!(record.settled_by_pane_release);
        assert_eq!(
            record.state,
            if in_flight {
                ProbeDeliveryState::Orphaned
            } else {
                ProbeDeliveryState::Abandoned
            }
        );
        boss_engine_app_test_support::server::proposal_probes::handle_undelivered_project_plan_review_probe(
            fx.server_state.clone(),
            fx.execution_id.clone(),
            probe,
            record.state,
            record.detail,
        )
        .await;
        assert!(
            !fx.server_state
                .work_db
                .get_execution(&fx.execution_id)
                .unwrap()
                .status
                .is_terminal()
        );
        assert_eq!(
            question_task(&fx.server_state, &fx.work_item_id).status,
            boss_protocol::TaskStatus::Active
        );
        // A probe can enter between the initial drain and removal of pane routing.
        let late = fx
            .server_state
            .queue_project_plan_review_probe(fx.execution_id.clone(), "late review".into());
        fx.server_state
            .worker_registry
            .take_worker_pane_for_run(&fx.execution_id);
        fx.server_state
            .abandon_pending_probes_for_terminated_run(&fx.execution_id, "worker pane released");
        let record = fx.server_state.probe_record(&late).unwrap();
        boss_engine_app_test_support::server::proposal_probes::handle_undelivered_project_plan_review_probe(
            fx.server_state.clone(),
            fx.execution_id.clone(),
            late,
            record.state,
            record.detail,
        )
        .await;
        assert!(
            !fx.server_state
                .work_db
                .get_execution(&fx.execution_id)
                .unwrap()
                .status
                .is_terminal()
        );
    }
}

#[tokio::test]
async fn consumed_review_interrupted_by_human_preserves_execution() {
    let fx = design_fixture();
    fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 7);
    fx.server_state
        .live_worker_states
        .set_activity_for_test(1, boss_protocol::WorkerActivity::Idle);
    let review = fx
        .server_state
        .queue_project_plan_review_probe(fx.execution_id.clone(), "review".into());
    fx.server_state
        .try_reserve_probe_for_delivery(&fx.execution_id, None, 0)
        .unwrap();
    fx.server_state
        .set_probe_lifecycle(&review, ProbeDeliveryState::Consumed);
    let human = fx
        .server_state
        .queue_probe(fx.execution_id.clone(), "human question".into(), true);
    fx.server_state
        .try_reserve_specific_probe_for_delivery(&fx.execution_id, &human, None, 0)
        .unwrap();
    assert_eq!(
        fx.server_state.settle_interrupted_probe_reply(&fx.execution_id, &human),
        vec![review.clone()]
    );
    let record = fx.server_state.probe_record(&review).unwrap();
    boss_engine_app_test_support::server::proposal_probes::handle_undelivered_project_plan_review_probe(
        fx.server_state.clone(),
        fx.execution_id.clone(),
        review,
        record.state,
        record.detail,
    )
    .await;
    assert!(
        !fx.server_state
            .work_db
            .get_execution(&fx.execution_id)
            .unwrap()
            .status
            .is_terminal()
    );
}

#[tokio::test]
async fn project_plan_value_review_flag_is_mirrored_for_prompt_composition() {
    let fx = design_doc_read::published_design_fixture();
    assert!(fx.server_state.work_db.project_plan_value_review_enabled().unwrap());
    call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::PROJECT_PLAN_VALUE_REVIEW_FLAG.into(),
            enabled: false,
            source: Some("test".into()),
        },
    )
    .await;
    assert!(!fx.server_state.work_db.project_plan_value_review_enabled().unwrap());
}

#[tokio::test]
async fn project_plan_scope_review_flag_is_mirrored_for_prompt_composition() {
    let fx = design_doc_read::published_design_fixture();
    assert!(fx.server_state.work_db.project_plan_scope_review_enabled().unwrap());
    call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::PROJECT_PLAN_SCOPE_REVIEW_FLAG.into(),
            enabled: false,
            source: Some("test".into()),
        },
    )
    .await;
    assert!(!fx.server_state.work_db.project_plan_scope_review_enabled().unwrap());
}
