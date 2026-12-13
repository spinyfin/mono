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
    ), 300).await;
}

#[tokio::test(start_paused = true)]
async fn missing_stop_network_failure_resumes_through_real_native_admission_without_reaping() {
    exercise_missing_stop_recovery(
        concat!(
            "• Kiro cannot reach the network. Check your connection and try again.\n",
            "▸ Credits: turn 6.01 • session 6.01 | Time: 55m 49s\n> ask a question or describe a task"
        ),
        30,
    )
    .await;
}

async fn exercise_missing_stop_recovery(pane: &'static str, delay: i64) {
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
    state
        .work_db
        .set_run_transcript_path_if_unset(&run, fixture.messages.to_str().unwrap())
        .unwrap();
    let runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token").capture_text(pane),
    );
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(super::super::tmux_stub::tmux_with_runner(runner.clone()));
    let control = state.boundary_control_for_run(&run).unwrap();
    assert!(!control.input_ready().unwrap());
    assert!(
        control
            .prepare_failed_turn_retry("> ask a question or describe a task")
            .is_err()
    );
    assert_eq!(pass(&state, now).await.nudged, 0);
    assert!(runner.text_writes().is_empty());
    assert_eq!(pass(&state, now + delay).await.nudged, 1);
    assert_eq!(
        runner.text_writes().len(),
        1,
        "continuation reached the same pane instead of a probe queue"
    );
    assert!(runner.text_writes()[0].contains("Continue your unfinished task"));
    // The native hook consumes the exact reserved prompt, as in production.
    let path = fixture.control.join("input-admission.json");
    let mut admission: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(admission["permitted"].is_string());
    admission["permitted"] = serde_json::Value::Null;
    admission["admitted"] = serde_json::json!(2);
    std::fs::write(&path, admission.to_string()).unwrap();
    fixture.append("turn_start", "continued", None);
    let working_runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
            .capture_text("Kiro is working"),
    );
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(super::super::tmux_stub::tmux_with_runner(working_runner));
    assert_eq!(pass(&state, now + 361).await.resumed, 0);
    assert_eq!(pass(&state, now + 900).await.resumed, 0);
    assert_eq!(runner.text_writes().len(), 1);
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
    fixture.append("turn_end", "continued", None);
    assert!(state.boundary_control_for_run(&run).unwrap().input_ready().unwrap());
    // A real Stop uses normal admission even after the refusal scrolls away.
    let ready_runner = Arc::new(RecordingPaneRunner::with_identity(
        "boss-probe-interrupt",
        "probe-interrupt-test-token",
    ));
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(super::super::tmux_stub::tmux_with_runner(ready_runner.clone()));
    boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
        state.as_ref(),
        &run,
        "Continue after the native Stop".into(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(ready_runner.text_writes(), vec!["Continue after the native Stop"]);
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
