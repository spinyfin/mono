use super::resume_transport::{ResumeTerminal, install};
use super::*;
use boss_dispatch_events::RecordingDispatchEventSink;
use boss_engine_runtime::transient_recovery::{RecoveryContext, run_one_pass};
use boss_engine_transient_error::RecoveryPolicy;

async fn pass(state: &Arc<ServerState>, now: i64) -> boss_engine_runtime::transient_recovery::TransientRecoveryOutcome {
    let sink = RecordingDispatchEventSink::new();
    let hosts = state.execution_coordinator.host_adapter_provider();
    let throttle = std::sync::Mutex::new(boss_engine_runtime::transient_recovery::CreditRecoveryThrottle::default());
    let cx = RecoveryContext {
        work_db: &state.work_db,
        live_states: &state.live_worker_states,
        coordinator: state.execution_coordinator.clone(),
        dispatch_events: &sink,
        policy: &RecoveryPolicy::default(),
        nudger: state.as_ref(),
        reaper: state.as_ref(),
        cube_client: state.cube_client.as_ref(),
        host_adapters: hosts.as_ref(),
        throttle: &throttle,
    };
    run_one_pass(&cx, &mut std::collections::HashSet::new(), now).await
}

#[tokio::test(start_paused = true)]
async fn missing_stop_credit_refusal_resumes_through_real_native_admission_without_reaping() {
    exercise_missing_stop_recovery(concat!(
        "• You're using credits faster than your rate limit allows. Please wait a few minutes before trying again.\n",
        "▸ Credits: turn 16.92 • session 16.92 | Time: 55m 45s\n> ask a question or describe a task"
    ), 300, false).await;
}

#[tokio::test(start_paused = true)]
async fn missing_stop_network_failure_resumes_through_real_native_admission_without_reaping() {
    exercise_missing_stop_recovery(
        concat!(
            "• Kiro cannot reach the network. Check your connection and try again.\n",
            "▸ Credits: turn 6.01 • session 6.01 | Time: 55m 49s\n> ask a question or describe a task"
        ),
        30,
        false,
    )
    .await;
}

async fn exercise_missing_stop_recovery(pane: &'static str, delay: i64, ended: bool) {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    state
        .work_db
        .start_execution_run(
            &run,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state.work_db.force_started_at_for_test(&run, now - 600).unwrap();
    let worker = state
        .execution_coordinator
        .worker_pool()
        .claim_worker(&run, None)
        .await
        .unwrap();
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    if ended {
        fixture.append("turn_end", "first", None);
        state.live_worker_states.apply_event(
            1,
            &WorkerEvent::Stop {
                session_id: "parent".into(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Completed,
            },
        );
    }
    state
        .work_db
        .set_run_transcript_path_if_unset(&run, fixture.messages.to_str().unwrap())
        .unwrap();
    let runner = Arc::new(ResumeTerminal::new(pane, fixture.clone(), Some(2)));
    install(&state, runner.clone());
    let control = state.boundary_control_for_run(&run).unwrap();
    assert_eq!(control.input_ready().unwrap(), ended);
    assert!(
        control
            .prepare_failed_turn_retry("> ask a question or describe a task")
            .is_err()
    );
    assert_eq!(pass(&state, now).await.nudged, 0);
    assert!(runner.recording.text_writes().is_empty());
    assert_eq!(pass(&state, now + delay).await.nudged, 1);
    assert_eq!(
        runner.recording.text_writes().len(),
        1,
        "continuation reached the same pane instead of a probe queue"
    );
    assert!(runner.recording.text_writes()[0].contains("Continue your unfinished task"));
    assert_eq!(
        runner.recording.return_presses(),
        2,
        "a swallowed first Return is retried without repasting"
    );
    let working_runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
            .capture_text("Kiro is working"),
    );
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(super::super::tmux_stub::tmux_with_runner(working_runner));
    assert_eq!(pass(&state, now + 361).await.resumed, 0);
    assert_eq!(pass(&state, now + 900).await.resumed, 0);
    assert_eq!(runner.recording.text_writes().len(), 1);
    assert_eq!(
        state.work_db.get_execution(&run).unwrap().status,
        boss_protocol::ExecutionStatus::Running
    );
    assert!(
        state
            .execution_coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(&run)
    );
    assert!(state.worker_registry.pane_for_run(&run).is_some());
    assert_eq!(worker, "worker-1");
    // A fresh control instance replays the persisted refusal and accepts the
    // later real boundary without demanding the missing first turn_end.
    fixture.append("turn_end", "continued-2", None);
    assert!(state.boundary_control_for_run(&run).unwrap().input_ready().unwrap());
    // A real Stop uses normal admission even after the refusal scrolls away.
    let ready_runner = Arc::new(ResumeTerminal::new(
        "> ask a question or describe a task",
        fixture.clone(),
        Some(1),
    ));
    install(&state, ready_runner.clone());
    boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
        state.as_ref(),
        &run,
        "Continue after the native Stop".into(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        ready_runner.recording.text_writes(),
        vec!["Continue after the native Stop"]
    );
}

#[tokio::test(start_paused = true)]
async fn credit_resume_does_not_interrupt_again_while_cancel_boundary_is_unflushed() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let _fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    let runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
            .capture_text("Kiro is working"),
    );
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(super::super::tmux_stub::tmux_with_runner(runner.clone()));
    assert!(!state.boundary_control_for_run(&run).unwrap().input_ready().unwrap());
    let result = boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
        state.as_ref(),
        &run,
        "Continue".into(),
        true,
    )
    .await;
    assert!(result.is_err(), "unflushed cancellation must not admit input");
    assert_eq!(runner.escape_presses(), 0);
    assert!(runner.text_writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn interrupted_connection_after_turn_end_is_verified_without_a_probe_or_interrupt() {
    exercise_missing_stop_recovery(
        "ran 105 commands · read 28 files · +3 more · 13 failed      2476.5s\nYour connection was interrupted. Please try again in a moment.\nCredits: turn 24.04 · session 24.04 | Time: 41m 41s\nboss-worker · claude-sonnet-5.5 · low · ◔ 0%\n›  ask a question or describe a task ↵",
        30, true,
    ).await;
}

#[tokio::test(start_paused = true)]
async fn unsubmitted_resume_is_cleared_and_reservation_released() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    let runner = Arc::new(ResumeTerminal::new(
        "> ask a question or describe a task",
        fixture.clone(),
        None,
    ));
    install(&state, runner.clone());
    let error = boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
        state.as_ref(),
        &run,
        "Continue the interrupted step".into(),
        true,
    )
    .await
    .unwrap_err();
    assert!(!error.is_worker_lost(), "{error}");
    assert!(error.message().contains("text cleared"), "{error}");
    assert_eq!(runner.recording.text_writes(), ["Continue the interrupted step"]);
    assert_eq!(runner.recording.return_presses(), 3);
    assert!(
        runner
            .recording
            .calls()
            .iter()
            .any(|call| call.last().is_some_and(|key| key == "C-u"))
    );
    assert!(state.boundary_control_for_run(&run).unwrap().input_ready().unwrap());
    assert!(
        state
            .work_db
            .get_metadata(&format!("kiro_pending_resume.{run}"))
            .unwrap()
            .is_none()
    );
    assert_eq!(state.pending_probe_count(&run), 0);
}

#[tokio::test(start_paused = true)]
async fn credit_path_owner_draft_keeps_the_worker_without_requeue() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    state
        .work_db
        .start_execution_run(
            &run,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state.work_db.force_started_at_for_test(&run, now - 600).unwrap();
    let _worker = state
        .execution_coordinator
        .worker_pool()
        .claim_worker(&run, None)
        .await
        .unwrap();
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    state
        .work_db
        .set_run_transcript_path_if_unset(&run, fixture.messages.to_str().unwrap())
        .unwrap();
    let idle = concat!(
        "• You're using credits faster than your rate limit allows. Please wait a few minutes before trying again.\n",
        "▸ Credits: turn 16.92 • session 16.92 | Time: 55m 45s\n",
        "boss-worker · claude-sonnet-5.5 · low · ◔ 0%\n",
        "›  ask a question or describe a task ↵"
    );
    let idle_runner = Arc::new(ResumeTerminal::new(idle, fixture.clone(), Some(1)));
    install(&state, idle_runner);
    assert_eq!(pass(&state, now).await.nudged, 0);
    let draft = concat!(
        "• You're using credits faster than your rate limit allows. Please wait a few minutes before trying again.\n",
        "▸ Credits: turn 16.92 • session 16.92 | Time: 55m 45s\n",
        "boss-worker · claude-sonnet-5.5 · low · ◔ 0%\n",
        "›  try again ↵"
    );
    let runner = Arc::new(ResumeTerminal::new(draft, fixture, Some(1)));
    install(&state, runner.clone());
    assert_eq!(pass(&state, now + 300).await.resumed, 0);
    assert_eq!(pass(&state, now + 300).await.nudged, 0);
    assert!(!runner.recording.wrote_text());
    assert_eq!(
        state.work_db.get_execution(&run).unwrap().status,
        boss_protocol::ExecutionStatus::Running
    );
    assert!(
        state
            .execution_coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(&run)
    );
    assert!(state.worker_registry.pane_for_run(&run).is_some());
}

#[tokio::test]
async fn readoption_settles_pending_delivery_before_the_native_watcher() {
    use boss_engine_runtime::agent_jsonl_progress::{IngressCheckpoint, IngressCheckpointStore};
    use boss_engine_runtime::spawn_flow::IngressReadoption;
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    let runner = Arc::new(ResumeTerminal::new("> Continue old step", fixture.clone(), Some(1)));
    install(&state, runner.clone());
    let driver = Arc::new(boss_engine_driver::kiro::KiroDriver::default());
    let boss_engine_driver::ProgressIngress::AgentJsonlFile(ingress) =
        boss_engine_driver::AgentDriver::progress_observation_wiring(
            driver.as_ref(),
            &boss_engine_driver::ProgressObservationConfig {
                events_socket_path: dir.path().join("events.sock"),
                lease_id: "fixture-lease".into(),
                run_id: run.clone(),
                workspace_path: dir.path().to_path_buf(),
                forwarder_binary: dir.path().join("unused-forwarder"),
            },
        )
    else {
        panic!("Kiro must observe its verified durable directory")
    };
    let sink = super::NativeProgressSink {
        state: state.clone(),
        events: Arc::default(),
    };
    state
        .agent_jsonl_progress_manager
        .prepare_run(&run, driver.clone(), ingress, sink, state.work_db.clone())
        .unwrap();
    state.agent_jsonl_progress_manager.activate_run(&run);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(IngressCheckpoint::Attached { consumed_bytes, .. }) =
                state.work_db.load_ingress_checkpoint(&run).unwrap()
                && consumed_bytes == std::fs::metadata(&fixture.messages).unwrap().len()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    state.agent_jsonl_progress_manager.stop_run(&run);
    state
        .boundary_control_for_run(&run)
        .unwrap()
        .authorize_input("Continue old step")
        .unwrap();
    let admission: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.control.join("input-admission.json")).unwrap()).unwrap();
    assert!(admission["permitted"].is_string());
    state
        .work_db
        .set_metadata(
            &format!("kiro_pending_resume.{run}"),
            &serde_json::json!({"text":"Continue old step", "generation":1}).to_string(),
        )
        .unwrap();
    state
        .work_db
        .set_metadata(
            &format!("kiro_credit_recovery.{run}"),
            &serde_json::json!({
                "evidence": "credits",
                "identity": "credits",
                "retry_at": boss_engine_utils::epoch_time::now_epoch_secs() + 180,
                "resume_at": null,
                "progress": "",
                "recovered": false
            })
            .to_string(),
        )
        .unwrap();
    let execution = state.work_db.get_execution(&run).unwrap();
    assert_eq!(
        state.readopt_progress_ingress(&execution, Some(driver)).await,
        IngressReadoption::Reestablished
    );
    assert!(
        state
            .work_db
            .get_metadata(&format!("kiro_pending_resume.{run}"))
            .unwrap()
            .is_none()
    );
    let admission: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.control.join("input-admission.json")).unwrap()).unwrap();
    assert!(admission["permitted"].is_null(), "{admission}");
    assert!(state.boundary_control_for_run(&run).unwrap().check_health().is_ok());
    assert!(!state.work_db.get_execution(&run).unwrap().status.is_terminal());
}

#[tokio::test(start_paused = true)]
async fn owner_draft_is_neither_submitted_nor_cleared() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    let runner = Arc::new(ResumeTerminal::new("> try again", fixture, Some(1)));
    install(&state, runner.clone());
    let error = state
        .resume_kiro_turn_verified(&run, "Continue".into(), true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not empty"));
    assert!(!runner.recording.wrote_text());
    assert_eq!(runner.recording.return_presses(), 0);
    assert!(
        !runner
            .recording
            .calls()
            .iter()
            .any(|call| call.last().is_some_and(|key| key == "C-u"))
    );
}

#[tokio::test(start_paused = true)]
async fn restarted_recovery_cleans_its_old_reservation_before_retrying() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    let runner = Arc::new(ResumeTerminal::new("> Continue old step", fixture, Some(1)));
    install(&state, runner.clone());
    state
        .boundary_control_for_run(&run)
        .unwrap()
        .authorize_input("Continue old step")
        .unwrap();
    state
        .work_db
        .set_metadata(
            &format!("kiro_pending_resume.{run}"),
            &serde_json::json!({"text":"Continue old step", "generation":1}).to_string(),
        )
        .unwrap();
    state
        .resume_kiro_turn_verified(&run, "Continue new step".into(), true)
        .await
        .unwrap();
    assert_eq!(runner.recording.text_writes(), ["Continue new step"]);
    assert_eq!(runner.recording.return_presses(), 1);
    assert!(
        runner
            .recording
            .calls()
            .iter()
            .any(|call| call.last().is_some_and(|key| key == "C-u"))
    );
}

#[tokio::test(start_paused = true)]
async fn kill_switch_restores_unverified_delivery() {
    use boss_engine_runtime::transient_recovery::WorkerNudger;
    let (state, dir) = test_server_state();
    state.feature_flags.set("kiro_verified_resume", false).unwrap();
    assert!(!state.verified_kiro_resume_enabled());
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    let runner = Arc::new(ResumeTerminal::new(
        "> ask a question or describe a task",
        fixture,
        None,
    ));
    install(&state, runner.clone());
    state
        .resume_failed_turn_worker(&run, "Continue".into(), true)
        .await
        .unwrap();
    assert_eq!(runner.recording.return_presses(), 1);
    assert!(
        state
            .work_db
            .get_metadata(&format!("kiro_pending_resume.{run}"))
            .unwrap()
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn failed_enter_clears_typed_prompt_from_composer() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    let runner = Arc::new(ResumeTerminal::new("> ask a question or describe a task", fixture, None).fail_enter());
    install(&state, runner.clone());
    let error = boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
        state.as_ref(),
        &run,
        "Continue the interrupted step".into(),
        true,
    )
    .await
    .unwrap_err();
    assert!(!error.is_worker_lost(), "{error}");
    assert_eq!(runner.recording.text_writes(), ["Continue the interrupted step"]);
    assert!(
        runner.composer_text().is_empty(),
        "composer must end empty after Enter failure, got: {:?}",
        runner.composer_text()
    );
    assert!(
        runner
            .recording
            .calls()
            .iter()
            .any(|call| call.last().is_some_and(|key| key == "C-u"))
    );
    assert!(state.boundary_control_for_run(&run).unwrap().input_ready().unwrap());
    assert!(
        state
            .work_db
            .get_metadata(&format!("kiro_pending_resume.{run}"))
            .unwrap()
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn driver_exited_during_resume_returns_worker_lost() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    fixture.append("turn_end", "first", None);
    let runner = Arc::new(
        RecordingPaneRunner::pane_reported_dead("boss-probe-interrupt")
            .capture_text("> ask a question or describe a task"),
    );
    *state.pane.delivery_tmux_override.write().unwrap() = Some(super::super::tmux_stub::tmux_with_runner(runner));
    let error = boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
        state.as_ref(),
        &run,
        "Continue the interrupted step".into(),
        true,
    )
    .await
    .unwrap_err();
    assert!(
        error.is_worker_lost(),
        "DriverExited must be classified as WorkerLost, got: {error:?}"
    );
    assert!(
        state
            .work_db
            .get_metadata(&format!("kiro_pending_resume.{run}"))
            .unwrap()
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn throttled_requests_turn_end_resumes_the_wedged_session_in_place() {
    exercise_throttled_turn_end(include_str!(env!("KIRO_THROTTLE_TURN_END_REQUESTS")), true, true).await;
}

#[tokio::test(start_paused = true)]
async fn throttled_credits_turn_end_resumes_the_wedged_session_in_place() {
    exercise_throttled_turn_end(include_str!(env!("KIRO_THROTTLE_TURN_END_CREDITS")), true, true).await;
}

fn card_status(state: &ServerState, run: &str) -> Option<String> {
    state
        .live_worker_states
        .snapshot()
        .into_iter()
        .find(|live| live.run_id == run)
        .and_then(|live| live.recovery_status)
}

/// Replay a recorded throttle turn end through the real Kiro admission
/// control: native attribution settles the placeholder by default; legacy
/// attribution requires releasing it before verified delivery without Escape.
async fn exercise_throttled_turn_end(native: &str, attribute_native_turns: bool, starts: bool) {
    let network = native.contains("ClientNetworkError");
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set("kiro_native_turn_attribution", attribute_native_turns)
        .unwrap();
    let run = register_working_worker_with_driver(&state, 1, Some("kiro"));
    state
        .work_db
        .start_execution_run(
            &run,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state.work_db.force_started_at_for_test(&run, now - 600).unwrap();
    state
        .execution_coordinator
        .worker_pool()
        .claim_worker(&run, None)
        .await
        .unwrap();
    tmux_hosted(&state, &run, 1);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    // The recording is the whole parent session: one admitted prompt whose
    // turn Kiro ended on a throttle.
    std::fs::write(&fixture.messages, native).unwrap();
    state
        .work_db
        .set_run_transcript_path_if_unset(&run, fixture.messages.to_str().unwrap())
        .unwrap();
    let runner = Arc::new(ResumeTerminal::new(
        "> ask a question or describe a task",
        fixture.clone(),
        starts.then_some(1),
    ));
    install(&state, runner.clone());
    let control = state.boundary_control_for_run(&run).unwrap();
    assert_eq!(control.input_ready().unwrap(), attribute_native_turns);
    if !attribute_native_turns {
        assert!(
            control
                .unsettled_detail()
                .unwrap()
                .contains("pending user record: true")
        );
    }

    assert_eq!(pass(&state, now).await.nudged, 0);
    assert_eq!(
        state.work_db.list_driver_exhaustion().unwrap().contains_key("kiro"),
        !network
    );
    if !network {
        let waiting = card_status(&state, &run).expect("card shows the provider wait");
        assert!(waiting.starts_with("waiting on Kiro rate limit"), "{waiting}");
    }
    assert!(runner.recording.text_writes().is_empty());

    assert_eq!(
        pass(&state, now + if network { 30 } else { 300 }).await.nudged,
        usize::from(starts)
    );
    let writes = runner.recording.text_writes();
    assert_eq!(writes.len(), 1, "continuation reached the same pane");
    assert!(writes[0].contains("Continue your unfinished task"));
    assert_eq!(
        runner.recording.escape_presses(),
        0,
        "the throttled turn had already ended"
    );
    if starts && !network {
        assert_eq!(
            card_status(&state, &run).as_deref(),
            Some("resuming after Kiro rate limit (attempt 1/3)")
        );
    } else if !starts {
        assert!(runner.composer_text().is_empty(), "unsubmitted engine text is cleared");
        assert_eq!(pass(&state, now + 361).await.resumed, 0);
        assert!(
            state
                .work_db
                .get_metadata(&format!("kiro_pending_resume.{run}"))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        state.work_db.get_execution(&run).unwrap().status,
        boss_protocol::ExecutionStatus::Running
    );
    assert!(
        state
            .execution_coordinator
            .worker_pool()
            .claimed_execution_ids()
            .await
            .contains(&run)
    );
    assert!(state.worker_registry.pane_for_run(&run).is_some());
}

#[tokio::test(start_paused = true)]
async fn throttled_turn_releases_placeholder_with_native_attribution_disabled() {
    exercise_throttled_turn_end(include_str!(env!("KIRO_THROTTLE_TURN_END_REQUESTS")), false, true).await;
}

#[tokio::test(start_paused = true)]
async fn throttled_turn_without_native_start_keeps_worker() {
    exercise_throttled_turn_end(include_str!(env!("KIRO_THROTTLE_TURN_END_REQUESTS")), true, false).await;
}

#[tokio::test(start_paused = true)]
async fn structured_network_turn_end_resumes_with_empty_placeholder_and_no_escape() {
    let native = include_str!(env!("KIRO_THROTTLE_TURN_END_CREDITS"))
        .replace("ClientThrottleError", "ClientNetworkError")
        .replace("THROTTLING", "NETWORK");
    // Keep the throttle wording deliberately: structured fields alone select
    // network recovery and its shorter backoff, with no quota hold.
    exercise_throttled_turn_end(&native, false, true).await;
}
