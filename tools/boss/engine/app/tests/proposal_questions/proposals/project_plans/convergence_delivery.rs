use super::delivery::{design_hook, wait_for_pane_paste};
use super::*;

const APPROVE: &str = "Approve as-is";
const SEND_BACK: &str = "Send back";
const SIMPLIFY: &str = "Use simpler approach";

fn convergence_assessment() -> boss_protocol::ProjectPlanConvergence {
    boss_protocol::ProjectPlanConvergence {
        trend: "Findings stayed open while the plan grew.".into(),
        cause: "Proving every guarded path ran adds counters and rare-switch rules.".into(),
        cost_assessment: "Existing enabled-duration records are enough for safe cleanup.".into(),
        simpler_approach: Some(boss_protocol::ProjectPlanSimplerApproach {
            description: "Use existing enabled-duration records for cleanup eligibility.".into(),
            gives_up: "This does not prove every guarded code path executed.".into(),
            dropped_requirement: "Execution proof for every flag before removal.".into(),
        }),
        no_simpler_approach: None,
        summary: Some(boss_protocol::ProjectPlanConvergenceSummary {
            cause: "Proving every guarded path ran keeps adding rules.".into(),
            approach: Some("Existing records already show when a flag is safe to remove.".into()),
            gives_up: Some("Proof that every guarded path ran.".into()),
            no_simpler_approach: None,
        }),
    }
}

async fn escalate_with_convergence(fx: &WorkerFixture, findings: Vec<String>) -> String {
    use boss_protocol::{GatekeeperOutcome, GatekeeperResolution};
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    submitted(submit(fx, ProposalKind::ProjectPlan, project_plan_payload()).await);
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
    let bg_pid: libc::pid_t = 99_976;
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
                situation: "Stuck across rounds.".into(),
                decision: "Escalate with simpler approach.".into(),
                reason: "One requirement drives repeated findings.".into(),
                actions: vec!["Raised convergence card.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanConvergenceEscalation {
                assessment: convergence_assessment(),
                findings,
            },
        },
    )
    .await;
    fx.server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap()
        .review
        .escalation_question_id
        .expect("convergence escalation question id")
}

async fn answer_choice(fx: &WorkerFixture, qid: &str, choice: &str) {
    let reply = call_plan_verb(
        &fx.server_state,
        None,
        FrontendRequest::AnswerOperatorQuestion {
            id: qid.to_owned(),
            answer: boss_protocol::OperatorAnswer::MultipleChoice {
                value: choice.to_owned(),
            },
            suppress_start: false,
        },
    )
    .await;
    assert!(
        matches!(reply, FrontendEvent::WorkItemUpdated { .. }),
        "expected WorkItemUpdated, got {reply:?}"
    );
}

#[tokio::test]
async fn parked_design_worker_receives_approve_as_is_and_releases_wait() {
    parked_convergence_choice(
        APPROVE,
        "approved your escalated project plan as-is",
        &["proceed with declaring delivery"],
        &[],
    )
    .await;
}

#[tokio::test]
async fn parked_design_worker_receives_send_back_and_releases_wait() {
    parked_convergence_choice(
        SEND_BACK,
        "declined the escalated project plan",
        &["Execution counters are incomplete.", "Address every finding"],
        &["Earlier findings about the dropped requirement no longer apply"],
    )
    .await;
}

#[tokio::test]
async fn parked_design_worker_receives_simpler_approach_and_releases_wait() {
    parked_convergence_choice(
        SIMPLIFY,
        "chose a simpler approach",
        &[
            "Use existing enabled-duration records for cleanup eligibility.",
            "This does not prove every guarded code path executed.",
            "Earlier findings about the dropped requirement no longer apply",
        ],
        &["Address every finding"],
    )
    .await;
}

async fn parked_convergence_choice(choice: &str, needle: &str, must_contain: &[&str], must_not_contain: &[&str]) {
    use boss_engine_app_fixtures::{dispatch_worker_event_fanout, proposal_probes};
    use boss_protocol::WorkerEvent;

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
        proposal_probes::install_live_tmux_delivery(&fx.server_state, &fx.execution_id, slot, "boss-plan-conv");

    let qid = escalate_with_convergence(&fx, vec!["Execution counters are incomplete.".into()]).await;

    // End the turn so the worker is idle, then confirm the escalation notice
    // probe so the delivery slot is free when the owner answers.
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

    submitted(
        submit(
            &fx,
            ProposalKind::Wait,
            json!({"reason": "waiting on owner", "duration_secs": 1800}),
        )
        .await,
    );
    assert!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_some()
    );

    answer_choice(&fx, &qid, choice).await;

    assert!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_none(),
        "answering {choice} must release the design worker's wait"
    );
    let delivered = wait_for_pane_paste(&runner, needle).await;
    assert!(delivered.contains("[project-plan-review]"), "{delivered}");
    for expected in must_contain {
        assert!(
            delivered.contains(expected),
            "expected {expected:?} in delivered message for {choice}: {delivered}"
        );
    }
    for forbidden in must_not_contain {
        assert!(
            !delivered.contains(forbidden),
            "did not expect {forbidden:?} in delivered message for {choice}: {delivered}"
        );
    }
}

#[tokio::test]
async fn busy_design_worker_receives_simpler_approach_at_next_turn_boundary() {
    use boss_engine_app_fixtures::{dispatch_worker_event_fanout, proposal_probes};
    use boss_protocol::WorkerEvent;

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
        proposal_probes::install_live_tmux_delivery(&fx.server_state, &fx.execution_id, slot, "boss-plan-conv-busy");

    // Start an active turn so the worker is busy when the owner answers.
    dispatch_worker_event_fanout(
        &fx.server_state,
        &design_hook(
            &fx.execution_id,
            WorkerEvent::UserPromptSubmit {
                session_id: "sess-1".into(),
                prompt: "draft plan".into(),
            },
            1,
        ),
    )
    .await;

    let qid = escalate_with_convergence(&fx, vec!["Execution counters are incomplete.".into()]).await;
    let writes_before = runner.text_writes();

    answer_choice(&fx, &qid, SIMPLIFY).await;

    // While the worker is busy, the direction stays queued rather than pasting mid-turn.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        runner.text_writes(),
        writes_before,
        "busy worker must not receive a pane paste mid-turn"
    );
    assert!(
        fx.server_state.pending_probe_count(&fx.execution_id) >= 1,
        "selected direction must be queued while the worker is busy"
    );

    // At the next Stop boundary, the queued probes are delivered.
    dispatch_worker_event_fanout(
        &fx.server_state,
        &design_hook(
            &fx.execution_id,
            WorkerEvent::Stop {
                session_id: "sess-1".into(),
                stop_reason: boss_protocol::StopReason::Completed,
                stop_hook_active: false,
            },
            2,
        ),
    )
    .await;
    let delivered = wait_for_pane_paste(&runner, "chose a simpler approach").await;
    assert!(delivered.contains("Use existing enabled-duration records for cleanup eligibility."));
    assert!(delivered.contains("Earlier findings about the dropped requirement no longer apply"));
}

#[tokio::test]
async fn approving_merged_design_from_convergence_card_enqueues_population() {
    use boss_protocol::{GatekeeperOutcome, GatekeeperResolution};
    use boss_work_db::gatekeeper_guard::GatekeeperBinding;

    let fx = design_doc_read::published_design_fixture();
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    boss_engine_runtime::populator::install(boss_engine_runtime::populator::PopulatorConfig {
        max_tasks: boss_engine_runtime::populator::DEFAULT_MAX_TASKS,
        publisher: fx.server_state.publisher.clone(),
        feature_flags: fx.server_state.feature_flags.clone(),
    });

    submitted(submit(&fx, ProposalKind::ProjectPlan, project_plan_payload()).await);
    let project_id = question_task(&fx.server_state, &fx.work_item_id)
        .project_id
        .expect("design task project_id");
    // Mark the design task merged (done) before escalating so the convergence
    // card is raised for a finished design (`closed = true`).
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&fx.work_item_id])
        .unwrap();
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
    let bg_pid: libc::pid_t = 99_977;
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
                situation: "Stuck across rounds.".into(),
                decision: "Escalate finished design.".into(),
                reason: "One requirement drives repeated findings.".into(),
                actions: vec!["Raised convergence card.".into()],
            },
            resolution: GatekeeperResolution::ProjectPlanConvergenceEscalation {
                assessment: convergence_assessment(),
                findings: vec!["Execution counters are incomplete.".into()],
            },
        },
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
        .expect("convergence escalation question id");

    answer_choice(&fx, &qid, APPROVE).await;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let count: i64 = fx
                .server_state
                .work_db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM tasks WHERE project_id = ?1 AND id != ?2 AND name = 'Storage'",
                    rusqlite::params![project_id, fx.work_item_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            if count > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("approving a merged design from the convergence card must enqueue population");
}
