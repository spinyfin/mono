use super::*;
use boss_engine_runtime::merge_when_ready;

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
        boss_engine_app::app::test_api::proposal_probes::handle_undelivered_project_plan_review_probe(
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
        boss_engine_app::app::test_api::proposal_probes::handle_undelivered_project_plan_review_probe(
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
    boss_engine_app::app::test_api::proposal_probes::handle_undelivered_project_plan_review_probe(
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

struct RecordingDirectMergeExecutor {
    next_result: std::sync::Mutex<Result<String, String>>,
    calls: std::sync::Mutex<Vec<(String, Option<String>)>>,
}

impl RecordingDirectMergeExecutor {
    fn succeeding(head_sha: &str) -> Arc<Self> {
        Arc::new(Self {
            next_result: std::sync::Mutex::new(Ok(head_sha.to_owned())),
            calls: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn set_failure(&self, message: &str) {
        *self.next_result.lock().unwrap() = Err(message.to_owned());
    }

    fn set_success(&self, head_sha: &str) {
        *self.next_result.lock().unwrap() = Ok(head_sha.to_owned());
    }
}

#[async_trait::async_trait]
impl merge_when_ready::DirectMergeExecutor for RecordingDirectMergeExecutor {
    async fn execute(&self, pr_url: &str) -> anyhow::Result<merge_when_ready::DirectMergeSuccess> {
        self.execute_matching_head(pr_url, None).await
    }

    async fn execute_matching_head(
        &self,
        pr_url: &str,
        expected_head_sha: Option<&str>,
    ) -> anyhow::Result<merge_when_ready::DirectMergeSuccess> {
        self.calls
            .lock()
            .unwrap()
            .push((pr_url.to_owned(), expected_head_sha.map(str::to_owned)));
        match self.next_result.lock().unwrap().clone() {
            Ok(head_sha) => Ok(merge_when_ready::DirectMergeSuccess { head_sha }),
            Err(msg) => Err(anyhow::anyhow!(msg)),
        }
    }

    async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

fn stored_populator_steps(state: &Arc<ServerState>) -> boss_engine_runtime::populator::LivePopulatorSteps {
    boss_engine_runtime::populator::LivePopulatorSteps {
        utility: state.utility_model.clone(),
        background_coordinator_enabled: true,
        stored_plan_merge_validation_enabled: true,
        mechanical_refactor_file_count_bypass_enabled: true,
    }
}

async fn call_merge_when_ready(
    state: &Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    work_item_id: &str,
) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, peer_pid);
    handle_request(
        ctx,
        FrontendRequest::MergeWhenReady {
            work_item_id: work_item_id.to_owned(),
            confirmed_revisions: vec![],
        },
    )
    .await;
    let response = sink.next().await.expect("MergeWhenReady must send a response");
    sink.close();
    response.payload
}

fn two_task_plan_payload() -> Value {
    json!({
        "entries": [
            {
                "title": "Schema and storage contract",
                "kind": "project_task",
                "deliverables": ["Add storage schema"],
                "likely_changed_files": ["src/storage.rs"],
                "estimated_changed_files": 4,
                "estimated_changed_lines": 180,
                "effort": "small",
                "reasoning": "Storage layer lands first.",
                "description": "Add storage persistence."
            },
            {
                "title": "Review disclosure UI",
                "kind": "project_task",
                "deliverables": ["Render plan disclosures in Review"],
                "likely_changed_files": ["src/ui.swift"],
                "estimated_changed_files": 5,
                "estimated_changed_lines": 210,
                "effort": "small",
                "reasoning": "Consumes storage projection.",
                "description": "Show size and scope decisions in Review."
            }
        ],
        "edges": [
            {
                "dependent": "Review disclosure UI",
                "prerequisite": "Schema and storage contract"
            }
        ],
        "notes": "Two capability slices."
    })
}

#[tokio::test]
async fn merge_signoff_end_to_end_delivery_human_only_merge_retry_and_exactly_once_population() {
    use boss_protocol::{
        DesignPlanMergeSignoffState, GatekeeperOutcome, GatekeeperResolution, ProjectPlanReviewStatus, TaskKind,
        TaskStatus,
    };
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let pr = design_doc_read::DesignPr::new(&[(
        design_doc_read::DOC,
        "# Design\n\n## Scope vs. the ask\n- Decision S1.\n",
    )]);
    let merge_exec = RecordingDirectMergeExecutor::succeeding("head1");
    let fx = design_doc_read::fixture_with_pr_and_merge_executor(&pr, Some(merge_exec.clone()));
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    let design_row = question_task(&fx.server_state, &fx.work_item_id);
    let product_id = design_row.product_id.clone();
    let project_id = design_row.project_id.clone().unwrap();
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE products SET repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            [&product_id],
        )
        .unwrap();

    // 1. Design worker submits plan -> coordinator reads doc and resolves ProjectPlanMergeSignoff.
    submitted(submit(&fx, ProposalKind::ProjectPlan, two_task_plan_payload()).await);
    let event = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    let bg_pid: libc::pid_t = 99_993;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event.id, Some("bg-tok"))
        .unwrap();
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    design_doc_read::read_whole_design_doc(&fx, bg_pid, &event.id).await;
    let resolved = call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Plan passed corrective checks.".into(),
                decision: "Defer scope signoff to Merge.".into(),
                reason: "Clean capability split; one scope choice disclosed.".into(),
                actions: vec!["Recorded merge-signoff disclosures.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanMergeSignoff {
                size_signoff: true,
                size_note: Some("Two focused PRs.".into()),
                scope_decisions: vec!["Decision S1: Keep v1 configuration local.".into()],
            },
        },
    )
    .await;
    assert!(
        matches!(resolved, FrontendEvent::GatekeeperEvent { .. }),
        "{resolved:?}"
    );

    // 2. Worker declares delivered and transitions cleanly to InReview (not blocked on Yes/No).
    submitted(
        submit(
            &fx,
            ProposalKind::RunDone,
            json!({"outcome": "delivered", "summary": "Published design PR"}),
        )
        .await,
    );
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&fx.execution_id],
        )
        .unwrap();
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            [&fx.work_item_id],
        )
        .unwrap();

    let in_review = question_task(&fx.server_state, &fx.work_item_id);
    assert_eq!(in_review.status, TaskStatus::InReview);
    assert_eq!(
        in_review.design_plan_signoff.as_ref().map(|s| s.state),
        Some(DesignPlanMergeSignoffState::PendingMerge)
    );

    // 3. Non-human MergeWhenReady (coordinator session) is refused and records no approval.
    match call_merge_when_ready(&fx.server_state, Some(bg_pid), &fx.work_item_id).await {
        FrontendEvent::WorkError { message } => {
            assert!(message.contains("human"), "{message}");
        }
        other => panic!("expected non-human MergeWhenReady refusal, got {other:?}"),
    }
    assert!(
        fx.server_state
            .work_db
            .project_plan_for_design_task(&fx.work_item_id)
            .unwrap()
            .unwrap()
            .review
            .merge_approval
            .is_none()
    );
    assert!(merge_exec.calls.lock().unwrap().is_empty());

    // 4. Failed Merge attempt clears the pre-recorded approval so no stale approval lingers.
    merge_exec.set_failure("GitHub 502 Bad Gateway");
    let failed_merge = call_merge_when_ready(&fx.server_state, None, &fx.work_item_id).await;
    assert!(
        matches!(failed_merge, FrontendEvent::WorkError { .. }),
        "{failed_merge:?}"
    );
    assert!(
        fx.server_state
            .work_db
            .project_plan_for_design_task(&fx.work_item_id)
            .unwrap()
            .unwrap()
            .review
            .merge_approval
            .is_none(),
        "failed direct merge must clear recorded merge approval"
    );

    // 5. Retried human Merge succeeds, pinning expected_head_sha == Some("head1").
    merge_exec.set_success("head1");
    let accepted_merge = call_merge_when_ready(&fx.server_state, None, &fx.work_item_id).await;
    assert!(
        matches!(accepted_merge, FrontendEvent::MergeWhenReadyAccepted { .. }),
        "{accepted_merge:?}"
    );
    assert_eq!(
        merge_exec.calls.lock().unwrap().last().cloned(),
        Some((design_doc_read::PR_URL.to_owned(), Some("head1".to_owned()))),
        "Direct merge must pin the exact reviewed head SHA"
    );
    assert_eq!(
        question_task(&fx.server_state, &fx.work_item_id)
            .design_plan_signoff
            .unwrap()
            .state,
        DesignPlanMergeSignoffState::MergeRequested
    );

    // 6. Merge poller observes the PR merged at head1 -> finalizes Approved and Populator stages tasks once.
    let probe = boss_engine_runtime::merge_poller::tests::StubProbe::new();
    probe.set_probe(
        design_doc_read::PR_URL,
        boss_engine_runtime::merge_poller::PrLifecycleProbe::builder()
            .url(design_doc_read::PR_URL.to_owned())
            .state(boss_engine_runtime::merge_poller::PrLifecycleState::Merged)
            .head_ref_oid("head1".to_owned())
            .labels(Vec::new())
            .review(boss_engine_runtime::merge_poller::PrReviewState::Unknown)
            .build(),
    );
    boss_engine_runtime::merge_poller::run_one_pass(
        &fx.server_state.work_db,
        probe.as_ref(),
        fx.server_state.publisher.as_ref(),
        None,
        None,
        None,
    )
    .await;

    assert_eq!(
        question_task(&fx.server_state, &fx.work_item_id).status,
        TaskStatus::Done
    );
    assert_eq!(
        fx.server_state
            .work_db
            .project_plan_for_design_task(&fx.work_item_id)
            .unwrap()
            .unwrap()
            .review
            .status,
        ProjectPlanReviewStatus::Approved
    );

    let pop_ctx = boss_engine_runtime::populator::PopulateContext {
        project_id: project_id.clone(),
        product_id: product_id.clone(),
        design_task_id: fx.work_item_id.clone(),
        pr_url: design_doc_read::PR_URL.to_owned(),
    };
    let steps = stored_populator_steps(&fx.server_state);
    let first_outcome = boss_engine_runtime::populator::Populator::run(
        &fx.server_state.work_db,
        &steps,
        &pop_ctx,
        boss_engine_runtime::populator::DEFAULT_MAX_TASKS,
        fx.server_state.publisher.as_ref(),
    )
    .await;
    assert_eq!(
        first_outcome,
        boss_engine_runtime::populator::PopulateOutcome::Staged {
            created: 2,
            edges: 1,
            skipped: 0,
            low_confidence: false,
        }
    );

    let project_tasks: Vec<_> = fx
        .server_state
        .work_db
        .list_tasks(&product_id, Some(&project_id), None, false)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TaskKind::ProjectTask)
        .collect();
    assert_eq!(project_tasks.len(), 2, "Populator must materialise the 2 planned tasks");

    // 7. A second population pass is idempotent (exactly-once task creation).
    let second_outcome = boss_engine_runtime::populator::Populator::run(
        &fx.server_state.work_db,
        &steps,
        &pop_ctx,
        boss_engine_runtime::populator::DEFAULT_MAX_TASKS,
        fx.server_state.publisher.as_ref(),
    )
    .await;
    assert_eq!(
        second_outcome,
        boss_engine_runtime::populator::PopulateOutcome::SkippedAlreadyPopulated,
        "second populate pass must skip: {second_outcome:?}"
    );
    let after_second: Vec<_> = fx
        .server_state
        .work_db
        .list_tasks(&product_id, Some(&project_id), None, false)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TaskKind::ProjectTask)
        .collect();
    assert_eq!(after_second.len(), 2);
}

#[tokio::test]
async fn unsigned_external_merge_blocks_populator_until_owner_yes_and_kill_switch_rolls_back_in_flight() {
    use boss_protocol::{
        GatekeeperOutcome, GatekeeperResolution, OperatorAnswer, ProjectPlanReviewStatus, TaskKind, TaskStatus,
    };
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let pr = design_doc_read::DesignPr::new(&[(design_doc_read::DOC, "# Design\n")]);
    let fx = design_doc_read::fixture_with_pr_and_merge_executor(&pr, None);
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    let design_row = question_task(&fx.server_state, &fx.work_item_id);
    let product_id = design_row.product_id.clone();
    let project_id = design_row.project_id.clone().unwrap();

    submitted(submit(&fx, ProposalKind::ProjectPlan, two_task_plan_payload()).await);
    let event = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    let bg_pid: libc::pid_t = 99_994;
    fx.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&event.id, Some("bg-tok"))
        .unwrap();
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
                situation: "Plan clean.".into(),
                decision: "Merge signoff.".into(),
                reason: "Disclose S1.".into(),
                actions: vec!["Recorded disclosures.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanMergeSignoff {
                size_signoff: false,
                size_note: None,
                scope_decisions: vec!["Decision S1: Keep v1 local.".into()],
            },
        },
    )
    .await;
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&fx.execution_id],
        )
        .unwrap();
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            [&fx.work_item_id],
        )
        .unwrap();

    // External merge on GitHub WITHOUT Boss Merge approval raises owner card and blocks Populator.
    let probe = boss_engine_runtime::merge_poller::tests::StubProbe::new();
    probe.set_probe(
        design_doc_read::PR_URL,
        boss_engine_runtime::merge_poller::PrLifecycleProbe::builder()
            .url(design_doc_read::PR_URL.to_owned())
            .state(boss_engine_runtime::merge_poller::PrLifecycleState::Merged)
            .head_ref_oid("head1".to_owned())
            .labels(Vec::new())
            .review(boss_engine_runtime::merge_poller::PrReviewState::Unknown)
            .build(),
    );
    boss_engine_runtime::merge_poller::run_one_pass(
        &fx.server_state.work_db,
        probe.as_ref(),
        fx.server_state.publisher.as_ref(),
        None,
        None,
        None,
    )
    .await;

    assert_eq!(
        question_task(&fx.server_state, &fx.work_item_id).status,
        TaskStatus::Done
    );
    let stored = fx
        .server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.review.status, ProjectPlanReviewStatus::Escalated);
    let qid = stored.review.escalation_question_id.expect("owner card raised");

    let pop_ctx = boss_engine_runtime::populator::PopulateContext {
        project_id: project_id.clone(),
        product_id: product_id.clone(),
        design_task_id: fx.work_item_id.clone(),
        pr_url: design_doc_read::PR_URL.to_owned(),
    };
    let steps = stored_populator_steps(&fx.server_state);
    let blocked_pop = boss_engine_runtime::populator::Populator::run(
        &fx.server_state.work_db,
        &steps,
        &pop_ctx,
        boss_engine_runtime::populator::DEFAULT_MAX_TASKS,
        fx.server_state.publisher.as_ref(),
    )
    .await;
    assert!(
        matches!(
            blocked_pop,
            boss_engine_runtime::populator::PopulateOutcome::RejectedInvalidBreakdown { .. }
        ),
        "unsigned external merge must refuse Populator before owner Yes: {blocked_pop:?}"
    );
    let tasks_before: Vec<_> = fx
        .server_state
        .work_db
        .list_tasks(&product_id, Some(&project_id), None, false)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind == TaskKind::ProjectTask)
        .collect();
    assert!(
        tasks_before.is_empty(),
        "unsigned external merge must not materialise project tasks before owner Yes"
    );

    // Owner answers Yes -> plan becomes Approved and Populator creates the tasks once.
    call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::AnswerOperatorQuestion {
            id: qid,
            answer: OperatorAnswer::YesNo { value: true },
            suppress_start: false,
        },
    )
    .await;
    let populated = boss_engine_runtime::populator::Populator::run(
        &fx.server_state.work_db,
        &steps,
        &pop_ctx,
        boss_engine_runtime::populator::DEFAULT_MAX_TASKS,
        fx.server_state.publisher.as_ref(),
    )
    .await;
    assert_eq!(
        populated,
        boss_engine_runtime::populator::PopulateOutcome::Staged {
            created: 2,
            edges: 1,
            skipped: 0,
            low_confidence: false,
        },
        "owner Yes must unblock Populator: {populated:?}"
    );

    // Runtime SetFeatureFlag kill switch converts an in-flight AwaitingMergeApproval design to Blocked.
    let fx2 = design_doc_read::published_design_fixture();
    fx2.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    submitted(submit(&fx2, ProposalKind::ProjectPlan, project_plan_payload()).await);
    let ev2 = fx2
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx2.work_item_id)
        .unwrap()
        .unwrap();
    fx2.server_state.set_bg_coordinator_pid(Some(bg_pid));
    fx2.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(&ev2.id, Some("bg-tok"))
        .unwrap();
    fx2.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: ev2.id.clone(),
        spawn_token: "bg-tok".into(),
    }));
    design_doc_read::read_whole_design_doc(&fx2, bg_pid, &ev2.id).await;
    call_plan_verb(
        &fx2.server_state,
        Some(bg_pid),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: ev2.id.clone(),
            outcome: GatekeeperOutcome {
                situation: "Plan clean.".into(),
                decision: "Merge signoff.".into(),
                reason: "Size signoff.".into(),
                actions: vec!["Recorded disclosures.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanMergeSignoff {
                size_signoff: true,
                size_note: None,
                scope_decisions: vec![],
            },
        },
    )
    .await;
    fx2.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&fx2.execution_id],
        )
        .unwrap();
    fx2.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            [&fx2.work_item_id],
        )
        .unwrap();

    call_plan_verb(
        &fx2.server_state,
        None,
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::PROJECT_PLAN_MERGE_APPROVAL_FLAG.into(),
            enabled: false,
            source: Some("test".into()),
        },
    )
    .await;
    assert_eq!(
        question_task(&fx2.server_state, &fx2.work_item_id).status,
        TaskStatus::Blocked
    );
}
