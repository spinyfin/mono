//! Interrupting probes on Kiro after the two native shapes that previously
//! left the pane permanently unsettled: the blank `user` record a cancelled
//! turn leaves, and turns Kiro starts itself for background-job notifications.

use super::*;
use serde_json::{Value, json};

fn row(id: &str, payload: Value) -> Value {
    json!({"id": id, "payload": payload})
}

fn hook_pass(id: &str) -> Value {
    row(
        id,
        json!({"type":"ContextualHookInvoked", "status":"completed", "name":"boss-UserPromptSubmit", "exitCode":0}),
    )
}

fn user(id: &str, text: &str) -> Value {
    row(id, json!({"type":"user", "content":[{"type":"text", "text":text}]}))
}

fn start(turn: &str) -> Value {
    row(
        &format!("start-{turn}"),
        json!({"type":"turn_start", "turnId":turn, "executionId":turn}),
    )
}

fn end(turn: &str, reason: &str) -> Value {
    row(
        &format!("end-{turn}"),
        json!({"type":"turn_end", "stopReason":reason, "turnId":turn, "executionId":turn}),
    )
}

/// Stand in for the prompt hook and KAS accepting the delivered probe text
/// and running its turn to completion.
fn run_delivered_prompt(fixture: &KiroNativeFixture, text: &str) {
    let path = fixture.control.join("input-admission.json");
    let mut admission: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    admission["admitted"] = json!(admission["admitted"].as_u64().unwrap() + 1);
    admission["permitted"] = Value::Null;
    admission["deadline_ms"] = Value::Null;
    admission["reserved_digest"] = Value::Null;
    std::fs::write(&path, admission.to_string()).unwrap();
    for record in [
        hook_pass("pass-probe"),
        user("probe", text),
        start("probe"),
        end("probe", "end_turn"),
    ] {
        fixture.append_row(&record);
    }
}

/// Queue an interrupting probe, cancel the active native turn with
/// `on_escape` once Escape is sent, and require the text to land.
async fn probe_is_delivered_after(admitted: u64, before: &[Value], on_escape: Vec<Value>) {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), admitted));
    for record in before {
        fixture.append_row(record);
    }
    let control = state.boundary_control_for_run(&run).unwrap();
    assert!(!control.input_ready().unwrap(), "a native turn is active");
    let probe = state.queue_probe(run.clone(), "declare your wait".into(), false);
    let boundary = {
        let fixture = fixture.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            while runner.escape_presses() == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            for record in &on_escape {
                fixture.append_row(record);
            }
        })
    };
    let confirmer = confirm_write_when_it_lands(&state, &runner, &run);
    let delivery = crate::app::probe_interrupt::deliver_probe_interrupting(&state, &run, &probe).await;
    boundary.await.unwrap();
    confirmer.await.unwrap();
    assert_eq!(
        delivery.interrupt,
        ProbeInterruptOutcome::Interrupted,
        "{:?}",
        delivery.detail
    );
    assert_eq!(delivery.state, ProbeDeliveryState::Consumed, "{:?}", delivery.detail);
    assert_eq!(runner.escape_presses(), 1);
    let written = runner.stdin();
    assert_eq!(written.len(), 1);
    let text = String::from_utf8_lossy(&written[0]).into_owned();
    assert!(text.contains("declare your wait"), "{text}");
    assert!(!control.input_ready().unwrap(), "the probe's own admission is pending");
    run_delivered_prompt(&fixture, &text);
    assert!(
        control.input_ready().unwrap(),
        "{}",
        control.unsettled_detail().unwrap()
    );
}

#[tokio::test]
async fn kiro_probe_lands_after_a_cancel_leaves_a_blank_user_record() {
    probe_is_delivered_after(1, &[], vec![end("first", "cancelled"), user("residue", "")]).await;
}

#[tokio::test]
async fn kiro_probe_lands_after_self_started_notification_turns() {
    probe_is_delivered_after(
        2,
        &[
            end("first", "cancelled"),
            user("residue", ""),
            hook_pass("pass-check-in"),
            user("check-in", "Check on background job 1"),
            start("check-in"),
            end("check-in", "end_turn"),
            user("job-ended", "Background job 1 ended with exit code 0"),
            start("notification"),
        ],
        vec![end("notification", "cancelled")],
    )
    .await;
}

#[tokio::test]
async fn kiro_cancelled_turn_clears_the_hung_warning() {
    use boss_engine_driver::{AgentDriver, ProgressSessionConfig, ProgressStreamSource};
    use boss_engine_live_worker_state::semantic_progress::{
        SemanticProgressCheckpoint, SemanticToolCondition, SemanticTurnCondition,
    };
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    let mut reader = boss_engine_driver::kiro::KiroDriver::default()
        .progress_session(&ProgressSessionConfig {
            run_id: Some(run.clone()),
            source: ProgressStreamSource::AgentJsonlFile,
            transcript_path: Some(fixture.messages.clone()),
            ..Default::default()
        })
        .unwrap();
    let dispatch = |events: Vec<WorkerEvent>| {
        let state = state.clone();
        let run = run.clone();
        async move {
            for event in events {
                crate::app::worker_events::dispatch_worker_event_fanout(
                    &state,
                    &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(event, Some(run.clone()), None),
                )
                .await;
            }
        }
    };
    // The seeded checkpoint stands for the fixture's first turn having been
    // in progress, silent, for a long time; the reader still has to see its
    // turn_start to correlate the cancellation.
    let first: Value = serde_json::from_str(std::fs::read_to_string(&fixture.messages).unwrap().trim()).unwrap();
    assert!(
        reader
            .normalize_progress_events(&first)
            .unwrap()
            .iter()
            .any(|event| matches!(event, WorkerEvent::UserPromptSubmit { .. }))
    );
    // Restart the slot from that persisted checkpoint, as after an engine
    // restart, so no in-flight tool from the shared fixture masks the hang.
    state
        .live_worker_states
        .register_spawn(3, run.clone(), boss_engine_driver::kiro::KIRO_SONNET_MODEL, 0, None);
    state.live_worker_states.seed_semantic_progress(
        3,
        &SemanticProgressCheckpoint {
            progress_at: "2000-01-01T00:00:00Z".into(),
            tool_condition: SemanticToolCondition::Idle,
            turn_condition: SemanticTurnCondition::InTurn,
        },
    );
    state
        .live_worker_states
        .set_progress_fidelity(3, boss_engine_driver::ProgressFidelity::Rich);
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let snapshot = state.live_worker_states.get(3).unwrap();
    assert!(
        state.worker_hung_since(&snapshot, false, now).is_some(),
        "silent turn is hung"
    );
    let mut events = Vec::new();
    for record in [end("first", "cancelled"), user("residue", "")] {
        fixture.append_row(&record);
        events.extend(reader.normalize_progress_events(&record).unwrap());
    }
    state.feature_flags.set("kiro_native_turn_attribution", false).unwrap();
    dispatch(events.clone()).await;
    assert!(state.deferred_native_boundaries.lock().unwrap().contains_key(&run));
    let snapshot = state.live_worker_states.get(3).unwrap();
    assert_eq!(
        state
            .live_worker_states
            .semantic_progress_for_slot(3)
            .unwrap()
            .turn_condition,
        SemanticTurnCondition::InTurn
    );
    assert!(state.worker_hung_since(&snapshot, false, now).is_some());

    state.feature_flags.set("kiro_native_turn_attribution", true).unwrap();
    state.retry_native_boundary(&run).await;
    assert!(!state.deferred_native_boundaries.lock().unwrap().contains_key(&run));
    let snapshot = state.live_worker_states.get(3).unwrap();
    assert_ne!(snapshot.activity, boss_protocol::WorkerActivity::Working);
    assert_eq!(
        state
            .live_worker_states
            .semantic_progress_for_slot(3)
            .unwrap()
            .turn_condition,
        SemanticTurnCondition::Ended
    );
    assert!(state.worker_hung_since(&snapshot, false, now).is_none());
}
