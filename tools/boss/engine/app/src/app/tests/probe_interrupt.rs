//! Interrupting probe delivery: cut the turn short, prove it stopped, then
//! type — and fail visibly when the turn will not stop.
//!
//! The defect these cover is the one `bossctl probe` used to state in its own
//! output: *"delivery is BEST-EFFORT … that boundary may never arrive while
//! the worker is still alive"*. A probe exists to redirect a worker that is
//! currently going the wrong way, so the case it could not serve — a worker
//! mid-run whose next turn boundary is its last — was the common case. Every
//! test here pins one property of the fix:
//!
//! * the interrupt happens **before** the write, and the write happens only
//!   after the turn is confirmed ended;
//! * an interrupt that does not take produces a **terminal, visibly failed**
//!   probe with **nothing typed into the pane**, not a quiet downgrade to
//!   boundary delivery;
//! * an already-parked worker is written to directly, with no pointless
//!   interrupt discarding work it was not doing;
//! * long multi-line probe text reaches the pane whole, through the same
//!   bracketed-paste path that fixed the tty canonical-line-length
//!   truncation — not a second hand-rolled pty write.

use super::*;

mod credit_recovery;
mod kiro_probe_delivery;
mod kiro_turn_attribution;
mod resume_transport;

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use boss_protocol::{ProbeDeliveryState, ProbeInterruptOutcome, WorkerEvent};
use boss_tmux::{CommandOutput, CommandRunner, Tmux};

use crate::app::executions;
use crate::app::probe_interrupt::{INTERRUPT_NOTICE, NUDGE_NOTICE};

use super::tmux_stub::RecordingPaneRunner;

/// Shared recording runner, aliased so interrupt-sequence assertions keep
/// reading as "what reached tmux", not a delivery-fixture type name.
type RecordingTmux = RecordingPaneRunner;

/// An isolated native Kiro session. It uses real driver contracts and generated
/// integrity artifacts; only the terminal transport is a recording stand-in.
struct KiroNativeFixture {
    control: std::path::PathBuf,
    messages: std::path::PathBuf,
    container: std::path::PathBuf,
}

impl KiroNativeFixture {
    fn new(run: &str, workspace: &Path, admitted: u64) -> Self {
        use boss_engine_driver::kiro::{KIRO_SONNET_MODEL, environment, home, integrity, profile};
        let container = home::kiro_run_container_for_run(run).unwrap();
        let control = home::control_dir_for_run(run).unwrap();
        let kiro = home::kiro_home_for_run(run).unwrap();
        for dir in [
            &control,
            &kiro.join("agents"),
            &kiro.join("settings"),
            &kiro.join("steering"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        boss_engine_driver::transcript_store::provision_durable_sessions(&kiro, "kiro", run).unwrap();
        let hook = control.join(integrity::HOOK_SCRIPT_FILENAME);
        std::fs::write(&hook, integrity::render_hook_script(&control, "check", None)).unwrap();
        std::fs::write(
            kiro.join("agents/boss-worker.json"),
            profile::render_agent_profile_json(&hook, KIRO_SONNET_MODEL).unwrap(),
        )
        .unwrap();
        std::fs::write(kiro.join("settings/cli.json"), profile::CLI_SETTINGS_JSON).unwrap();
        for name in ["kiro-exec.py", integrity::INTEGRITY_CHECK_SCRIPT_FILENAME] {
            std::fs::write(control.join(name), "# isolated fixture\n").unwrap();
        }
        let binary = environment::KiroBinaryIdentity::builder()
            .executable_path(control.join("unused-cli"))
            .cli_version("3.8.1")
            .sha256("fixture")
            .size_bytes(0)
            .build();
        let manifest = integrity::write_integrity_artifacts(
            &integrity::KiroIntegrityArtifactsInput::builder()
                .run_id(run)
                .worker_kind(boss_engine_driver::WorkerKind::Standard)
                .workspace_path(workspace)
                .kiro_home(&kiro)
                .process_home(&container.join("home"))
                .control_dir(&control)
                .dump_dir(&container.join("dump"))
                .tmp_dir(&container.join("tmp"))
                .binary_identity(&binary)
                .handshake_token("check")
                .expected_model(KIRO_SONNET_MODEL)
                .build(),
        )
        .unwrap();
        std::fs::write(home::workspace_path_stamp(&control), workspace.to_str().unwrap()).unwrap();
        std::fs::write(
            control.join(integrity::BOUND_SESSION_FILENAME),
            serde_json::json!({"session_id":"parent", "workspace_key":manifest.workspace_key}).to_string(),
        )
        .unwrap();
        for (name, event) in [
            (integrity::HANDSHAKE_ATTESTATION_FILENAME, "UserPromptSubmit"),
            (integrity::SESSION_START_ATTESTATION_FILENAME, "SessionStart"),
        ] {
            std::fs::write(control.join(name), serde_json::json!({"session_id":"parent", "cwd":workspace, "hook_event_name":event, "blocked":true, "at_unix_ms":1}).to_string()).unwrap();
        }
        std::fs::write(
            control.join("input-admission.json"),
            serde_json::json!({"admitted":admitted, "permitted":null, "interrupting":false, "stopped":false})
                .to_string(),
        )
        .unwrap();
        let messages = kiro
            .join("sessions")
            .join(manifest.workspace_key)
            .join("parent/messages.jsonl");
        std::fs::create_dir_all(messages.parent().unwrap()).unwrap();
        std::fs::write(&messages, "").unwrap();
        let fixture = Self {
            control,
            messages,
            container,
        };
        fixture.append("turn_start", "first", None);
        fixture
    }

    fn append(&self, kind: &str, turn: &str, session: Option<&str>) {
        self.append_row(
            &serde_json::json!({"id":format!("{kind}-{turn}-{session:?}"), "sessionId": session,
            "payload":{"type":kind, "turnId":turn, "name":"Stop", "stopReason":"cancelled"}}),
        );
    }

    fn append_row(&self, row: &serde_json::Value) {
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new().append(true).open(&self.messages).unwrap(),
            "{row}"
        )
        .unwrap();
    }
}

impl Drop for KiroNativeFixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.container).unwrap();
    }
}

#[derive(Clone)]
struct NativeProgressSink {
    state: Arc<ServerState>,
    events: Arc<std::sync::Mutex<Vec<WorkerEvent>>>,
}

#[async_trait]
impl boss_engine_runtime::stdout_progress::WorkerEventSink for NativeProgressSink {
    fn progress_identity_store(&self) -> Option<Arc<dyn boss_engine_driver::ProgressIdentityStore>> {
        Some(self.state.work_db.clone())
    }

    async fn dispatch_worker_event(&self, incoming: boss_engine_runtime::events_socket::IncomingHookEvent) {
        self.state.live_worker_states.apply_event(3, &incoming.event);
        self.events.lock().unwrap().push(incoming.event);
    }
}

#[tokio::test]
async fn kiro_native_ingress_restores_sqlite_checkpoint_and_drains_final_parent_boundary() {
    use boss_engine_runtime::agent_jsonl_progress::{
        AgentJsonlProgressManager, IngressCheckpoint, IngressCheckpointStore,
    };
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    register_tmux_identity_for_test(&state, &run, "native-checkpoint", "native-token");
    let fixture = KiroNativeFixture::new(&run, dir.path(), 2);
    fixture.append("turn_end", "first", None);
    fixture.append("turn_start", "second", None);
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
    let before = AgentJsonlProgressManager::new();
    let before_sink = NativeProgressSink {
        state: state.clone(),
        events: Arc::default(),
    };
    before
        .prepare_run(
            &run,
            driver.clone(),
            ingress,
            before_sink.clone(),
            state.work_db.clone(),
        )
        .unwrap();
    before.activate_run(&run);
    let checkpoint = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(checkpoint @ IngressCheckpoint::Attached { consumed_bytes, .. }) =
                state.work_db.load_ingress_checkpoint(&run).unwrap()
                && consumed_bytes == std::fs::metadata(&fixture.messages).unwrap().len()
            {
                break checkpoint;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    before.stop_run(&run);
    drop(before);
    assert!(
        matches!(boss_engine_runtime::agent_jsonl_discovery::probe_correlated_rollout(state.work_db.as_ref(), &run, 0),
        boss_engine_driver::discovery::RolloutLiveness::Present { correlation: Ok(ref session), .. } if session == "parent")
    );
    assert_eq!(
        before_sink
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, WorkerEvent::Stop { .. }))
            .count(),
        1
    );
    fixture.append("ContextualHookInvoked", "first", None);
    fixture.append("turn_end", "second", Some("child"));
    // The shared reader checkpoints semantic events. This subsequent native
    // activity proves it consumed both ignored records without inventing Stop.
    fixture.append("assistant", "second", None);
    let after = AgentJsonlProgressManager::new();
    let after_sink = NativeProgressSink {
        state: state.clone(),
        events: Arc::default(),
    };
    after
        .resume_run(&run, driver, checkpoint, after_sink.clone(), state.work_db.clone())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(IngressCheckpoint::Attached { consumed_bytes, .. }) =
                state.work_db.load_ingress_checkpoint(&run).unwrap()
                && consumed_bytes == std::fs::metadata(&fixture.messages).unwrap().len()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        after_sink.events.lock().unwrap().as_slice(),
        [WorkerEvent::ModelProgress { .. }]
    ));
    assert_eq!(
        state.live_worker_states.get(3).unwrap().activity,
        boss_protocol::WorkerActivity::Working
    );
    fixture.append("turn_end", "second", None);
    after.drain_run(&run);
    tokio::time::timeout(Duration::from_secs(5), async {
        while after_sink.events.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        after_sink.events.lock().unwrap().as_slice(),
        [
            WorkerEvent::ModelProgress { .. },
            WorkerEvent::Stop {
                stop_reason: boss_protocol::StopReason::Interrupted,
                ..
            }
        ]
    ));
}

#[tokio::test]
async fn kiro_cancel_discards_boss_queue_and_cancels_admitted_native_queue() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 2));
    let (_, queued) = state
        .send_input_to_worker_with_receipt(&run, "held follow-up".into())
        .await
        .unwrap();
    assert!(queued.is_some());
    assert!(runner.stdin().is_empty());
    let producer = {
        let fixture = fixture.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            while runner.escape_presses() == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            fixture.append("turn_end", "first", None);
            fixture.append("ContextualHookInvoked", "first", None);
            fixture.append("turn_start", "queued", None);
            fixture.append("turn_end", "queued", Some("child"));
            while runner.escape_presses() < 2 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            fixture.append("turn_end", "queued", None);
        })
    };
    let result = tokio::time::timeout(Duration::from_secs(8), state.interrupt_worker_pane(&run))
        .await
        .unwrap()
        .unwrap();
    producer.await.unwrap();
    assert_eq!(result, 3);
    assert_eq!(runner.escape_presses(), 2);
    assert!(runner.stdin().is_empty());
    assert_eq!(
        state.probe_lifecycle_state(&queued.unwrap()),
        Some(ProbeDeliveryState::Dropped)
    );
    let admission: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.control.join("input-admission.json")).unwrap()).unwrap();
    assert_eq!(admission["interrupting"], false);
}

#[tokio::test]
async fn kiro_unconfirmed_interrupt_reports_reason_and_preserves_worker_and_queue() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    fixture.append("ContextualHookInvoked", "first", None);
    fixture.append("turn_end", "first", Some("child"));
    let queued = state.queue_probe(run.clone(), "follow-up".into(), false);
    let error = state.interrupt_worker_pane(&run).await.unwrap_err();
    assert!(error.to_string().contains("did not settle"), "{error}");
    assert!(error.to_string().contains("worker left running"), "{error}");
    assert!(error.to_string().contains("active turn: Some(\"first\")"), "{error}");
    assert_eq!(runner.escape_presses(), 3);
    assert!(!state.work_db.get_execution(&run).unwrap().status.is_terminal());
    assert_eq!(state.worker_registry.slot_for_run(&run), Some(3));
    assert_eq!(state.probe_lifecycle_state(&queued), Some(ProbeDeliveryState::Queued));
    let admission: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.control.join("input-admission.json")).unwrap()).unwrap();
    assert_eq!(admission["interrupting"], false);
    assert_eq!(admission["stopped"], false);
    assert!(runner.stdin().is_empty());
}

#[tokio::test]
async fn kiro_cancelled_turn_delivers_queued_input_after_boundary_flush_race() {
    use boss_engine_driver::{AgentDriver, ProgressSessionConfig, ProgressStreamSource};
    use std::io::Write;
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    let (_, queued) = state
        .send_input_to_worker_with_receipt(&run, "please continue".into())
        .await
        .unwrap();
    let queued = queued.unwrap();
    let driver = boss_engine_driver::kiro::KiroDriver::default();
    let mut reader = driver
        .progress_session(&ProgressSessionConfig {
            run_id: Some(run.clone()),
            source: ProgressStreamSource::AgentJsonlFile,
            transcript_path: Some(fixture.messages.clone()),
            ..Default::default()
        })
        .unwrap();
    let start: serde_json::Value =
        serde_json::from_str(std::fs::read_to_string(&fixture.messages).unwrap().trim()).unwrap();
    reader.normalize_progress_events(&start).unwrap();
    let pause = serde_json::json!({"id":"cancelled", "payload":{"type":"session_event", "category":"session_pause",
        "context":{"executionId":"first", "status":"aborted"}}});
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.messages)
        .unwrap();
    writeln!(file, "{pause}").unwrap();
    // The tailer can emit the boundary while a subsequent native row is still
    // being appended. The control reader correctly refuses this partial tail.
    write!(
        file,
        "{}",
        serde_json::json!({"id":"end", "payload":{"type":"turn_end", "turnId":"first", "stopReason":"cancelled"}})
    )
    .unwrap();
    let events = reader.normalize_progress_events(&pause).unwrap();
    assert!(matches!(
        events.as_slice(),
        [WorkerEvent::Stop {
            stop_reason: boss_protocol::StopReason::Interrupted,
            ..
        }]
    ));
    state.live_worker_states.apply_event(3, &events[0]);
    let stop =
        boss_engine_runtime::events_socket::IncomingHookEvent::for_test(events[0].clone(), Some(run.clone()), None);
    super::super::worker_events::dispatch_probe_on_stop(&state, &stop).await;
    assert_eq!(state.probe_lifecycle_state(&queued), Some(ProbeDeliveryState::Queued));
    assert!(runner.try_last_paste().is_none());
    state.start_native_control_watch(&run);
    writeln!(file).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while runner.try_last_paste().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runner.last_paste(), "please continue");
    assert_eq!(runner.escape_presses(), 0);
    assert!(!state.work_db.get_execution(&run).unwrap().status.is_terminal());
}

#[tokio::test]
async fn kiro_partial_final_row_retries_completion_without_a_queued_probe_once() {
    use std::io::Write;
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let _runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    let pause = serde_json::json!({"id":"pause", "payload":{"type":"session_event", "category":"session_pause",
        "context":{"executionId":"first", "status":"aborted"}}});
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.messages)
        .unwrap();
    writeln!(file, "{pause}").unwrap();
    write!(
        file,
        "{}",
        serde_json::json!({"id":"end", "payload":{"type":"turn_end", "turnId":"first", "stopReason":"cancelled"}})
    )
    .unwrap();
    assert_eq!(state.pending_probe_count(&run), 0);
    super::super::worker_events::dispatch_worker_event_fanout(&state, &interrupted_stop(&run)).await;
    assert!(!state.work_db.execution_stop_seen(&run).unwrap());
    assert!(state.deferred_native_boundaries.lock().unwrap().contains_key(&run));
    state.retry_native_boundary(&run).await;
    assert!(!state.work_db.execution_stop_seen(&run).unwrap());
    writeln!(file).unwrap();
    state.retry_native_boundary(&run).await;
    assert!(state.work_db.execution_stop_seen(&run).unwrap());
    assert!(!state.deferred_native_boundaries.lock().unwrap().contains_key(&run));
    let sequence = state.next_fanout_seq();
    state.retry_native_boundary(&run).await;
    assert_eq!(state.next_fanout_seq(), sequence + 1, "no second fanout");
}

#[tokio::test]
async fn kiro_deferred_completion_does_not_apply_to_a_new_native_generation() {
    use std::io::Write;
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    fixture.append("turn_end", "first", None);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.messages)
        .unwrap();
    write!(file, "{{").unwrap();
    super::super::worker_events::dispatch_worker_event_fanout(&state, &interrupted_stop(&run)).await;
    assert!(state.deferred_native_boundaries.lock().unwrap().contains_key(&run));
    writeln!(file, "}}").unwrap();
    fixture.append("turn_start", "next", None);
    state.retry_native_boundary(&run).await;
    assert!(!state.work_db.execution_stop_seen(&run).unwrap());
    assert!(!state.deferred_native_boundaries.lock().unwrap().contains_key(&run));
}

#[tokio::test]
async fn kiro_interrupting_probe_writes_only_after_the_native_boundary() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    let discarded = state.queue_probe(run.clone(), "old follow-up".into(), false);
    let probe = state.queue_probe(run.clone(), "inspect the current state".into(), false);
    let boundary = {
        let fixture = fixture.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            while runner.escape_presses() == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert!(runner.stdin().is_empty(), "probe cannot enter the running composer");
            fixture.append("turn_end", "first", None);
        })
    };
    let confirmer = confirm_write_when_it_lands(&state, &runner, &run);
    let delivery = super::super::probe_interrupt::deliver_probe_interrupting(&state, &run, &probe).await;
    boundary.await.unwrap();
    confirmer.await.unwrap();
    assert_eq!(delivery.interrupt, ProbeInterruptOutcome::Interrupted);
    assert_eq!(delivery.state, ProbeDeliveryState::Consumed);
    assert_eq!(runner.escape_presses(), 1);
    assert_eq!(runner.stdin().len(), 1);
    assert_eq!(
        state.probe_lifecycle_state(&discarded),
        Some(ProbeDeliveryState::Dropped)
    );
}

#[tokio::test]
async fn kiro_engine_restart_preserves_generation_against_child_events_and_late_stop() {
    use boss_engine_driver::{AgentDriver, ProgressSessionConfig, ProgressStreamSource};
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    let driver = boss_engine_driver::kiro::KiroDriver::default();
    let config = ProgressSessionConfig {
        run_id: Some(run.clone()),
        source: ProgressStreamSource::AgentJsonlFile,
        transcript_path: Some(fixture.messages.clone()),
        ..Default::default()
    };
    let mut reader = driver.progress_session(&config).unwrap();
    for (kind, turn) in [("turn_start", "old"), ("turn_end", "old"), ("turn_start", "new")] {
        reader
            .normalize_progress_events(
                &serde_json::json!({"payload":{"type":kind,"turnId":turn,"stopReason":"cancelled"}}),
            )
            .unwrap();
    }
    let persisted = serde_json::to_vec(&reader.resume_state().unwrap()).unwrap();
    drop(reader);
    let mut reader = driver.progress_session(&config).unwrap();
    reader
        .restore_resume_state(&serde_json::from_slice(&persisted).unwrap())
        .unwrap();
    for raw in [
        serde_json::json!({"hook_event_name":"Stop","session_id":"parent"}),
        serde_json::json!({"payload":{"type":"ContextualHookInvoked","name":"Stop","turnId":"old"}}),
        serde_json::json!({"sessionId":"child","payload":{"type":"turn_end","turnId":"new","stopReason":"cancelled"}}),
    ] {
        assert!(reader.normalize_progress_events(&raw).unwrap().is_empty());
    }
    assert_eq!(
        state.live_worker_states.get(3).unwrap().activity,
        boss_protocol::WorkerActivity::Working
    );
    let events = reader
        .normalize_progress_events(
            &serde_json::json!({"payload":{"type":"turn_end","turnId":"new","stopReason":"cancelled"}}),
        )
        .unwrap();
    assert_eq!(events.len(), 1);
    state.live_worker_states.apply_event(3, &events[0]);
    assert_ne!(
        state.live_worker_states.get(3).unwrap().activity,
        boss_protocol::WorkerActivity::Working
    );
}

/// Point `server_state`'s pane delivery at a recording tmux and register
/// `run_id` as a tmux-hosted pane on `slot_id`.
pub(super) fn tmux_hosted(server_state: &Arc<ServerState>, run_id: &str, slot_id: u8) -> Arc<RecordingTmux> {
    const SPAWN_TOKEN: &str = "probe-interrupt-test-token";
    let session_name = "boss-probe-interrupt";
    let runner = Arc::new(RecordingPaneRunner::with_identity(session_name, SPAWN_TOKEN));
    server_state
        .worker_registry
        .register_tmux_run_slot(run_id, slot_id, session_name);
    if server_state.work_db.get_execution(run_id).is_ok() {
        register_tmux_identity_for_test(server_state, run_id, session_name, SPAWN_TOKEN);
    }
    *server_state.pane.delivery_tmux_override.write().unwrap() =
        Some(super::tmux_stub::tmux_with_runner(runner.clone()));
    runner
}

pub(super) fn dispatch_for(state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-1")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

pub(super) async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(
        sink.next().await.is_none(),
        "handler must send exactly one response, got a second",
    );
    response
}

pub(super) fn probe_request(run_id: &str, text: &str) -> FrontendRequest {
    FrontendRequest::ProbeRun {
        run_id: run_id.to_owned(),
        text: text.to_owned(),
        urgent: false,
        interrupt: true,
    }
}

/// Park `slot_id` at its prompt, as the driver's turn-boundary signal would
/// once the interrupted turn actually unwinds.
fn park_slot(server_state: &ServerState, slot_id: u8) {
    server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Interrupted,
        },
    );
}

/// Spawn a task that watches `runner` for the interrupt keystroke and then
/// parks the slot — standing in for the driver's turn-boundary signal
/// arriving after a real Esc (Claude's `Stop` hook, Codex's rollout
/// `turn_aborted`, Grok's recovery observer).
///
/// Deliberately keyed on the Escape actually being *sent*: parking
/// unconditionally would let a test pass even if the engine typed first and
/// interrupted second, which is the exact ordering bug this whole path
/// exists to prevent.
pub(super) fn park_once_interrupted(
    server_state: &Arc<ServerState>,
    runner: &Arc<RecordingTmux>,
    slot_id: u8,
) -> tokio::task::JoinHandle<()> {
    let server_state = server_state.clone();
    let runner = runner.clone();
    tokio::spawn(async move {
        for _ in 0..2000 {
            if runner.escape_presses() > 0 {
                park_slot(&server_state, slot_id);
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("engine never sent an interrupt keystroke");
    })
}

/// Confirm the injected text the way the worker's CLI does, by firing the
/// `UserPromptSubmit` hook once the pane write has gone out. Reads the text
/// back out of what actually reached tmux rather than reconstructing it, so
/// the confirmation cannot accidentally paper over a mangled write.
pub(super) fn confirm_write_when_it_lands(
    server_state: &Arc<ServerState>,
    runner: &Arc<RecordingTmux>,
    run_id: &str,
) -> tokio::task::JoinHandle<()> {
    let server_state = server_state.clone();
    let runner = runner.clone();
    let run_id = run_id.to_owned();
    tokio::spawn(async move {
        for _ in 0..4000 {
            if let Some(written) = runner.stdin().first() {
                let prompt = String::from_utf8_lossy(written).into_owned();
                dispatch_live_worker_state(
                    &server_state,
                    &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                        WorkerEvent::UserPromptSubmit {
                            session_id: "test-sess".into(),
                            prompt,
                        },
                        Some(run_id.clone()),
                        None,
                    ),
                )
                .await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("engine never wrote the probe text into the pane");
    })
}

// ── The headline behaviour ──────────────────────────────────────────────────

/// A probe against a **genuinely mid-turn** worker interrupts the turn,
/// confirms it ended, and only then writes — and the write carries the notice
/// telling the worker its last action was cut off.
///
/// The ordering assertion is the substance: the Escape must precede the text.
/// A write issued into a still-running turn is how injected input gets
/// swallowed or re-read as an answer to something else.
#[tokio::test]
async fn interrupting_probe_cuts_the_turn_short_before_writing() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 3, None);
    let runner = tmux_hosted(&server_state, &run_id, 3);
    let parker = park_once_interrupted(&server_state, &runner, 3);
    let confirmer = confirm_write_when_it_lands(&server_state, &runner, &run_id);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "stop — you are building the wrong target"),
    )
    .await;
    parker.await.expect("parker task");
    confirmer.await.expect("confirmer task");

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            probe_id,
            state,
            interrupt,
            interrupt_attempts,
            ..
        } => {
            let status_sink = make_session_sink();
            executions::handle_probe_status(
                dispatch_for(&server_state, &status_sink),
                FrontendRequest::ProbeStatus { probe_id },
            )
            .await;
            match sole_response(&status_sink).await {
                FrontendEvent::ProbeStatusResult {
                    detail: Some(detail),
                    submitted,
                    resumed,
                    ..
                } => {
                    assert!(detail.contains("submitted=true"));
                    assert!(detail.contains("resumed=confirmed"));
                    assert_eq!(submitted, Some(true));
                    assert_eq!(resumed, Some(boss_protocol::ProbeResumeEvidence::Confirmed));
                }
                other => panic!("status must report submission evidence: {other:?}"),
            }
            assert_eq!(
                state,
                ProbeDeliveryState::Consumed,
                "the worker's CLI confirmed the prompt, so this is a delivery, not an intention",
            );
            assert_eq!(interrupt, ProbeInterruptOutcome::Interrupted);
            assert_eq!(interrupt_attempts, 1, "one Escape was enough for this driver");
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }

    // Ordering: interrupt first, text second. Never the reverse.
    let calls = runner.calls();
    let escape_at = calls
        .iter()
        .position(|call| call.last().map(String::as_str) == Some("Escape"))
        .expect("an Escape must have been sent");
    let text_at = calls
        .iter()
        .position(|call| call.contains(&"load-buffer".to_owned()))
        .expect("the probe text must have been written");
    assert!(
        escape_at < text_at,
        "the interrupt must precede the write; got calls {calls:?}",
    );
    assert_eq!(runner.escape_presses(), 1, "one probe must not interrupt repeatedly");

    let written = String::from_utf8(runner.stdin().first().cloned().expect("text reached load-buffer")).unwrap();
    assert!(
        written.starts_with(INTERRUPT_NOTICE),
        "an interrupted worker must be told its last action was cut off: {written}",
    );
    assert!(written.contains("stop — you are building the wrong target"));
}

/// The driver that this change matters most for. Grok declares
/// `MidTurnPaneInput::Rejects`, so a mid-turn probe to it used to be accepted
/// with the `next_turn_boundary` expectation — the one the CLI has to warn is
/// best-effort and "may never arrive while the worker is still alive".
/// Interrupting makes the boundary happen, so the same probe now lands.
#[tokio::test]
async fn interrupting_probe_lands_on_a_driver_that_refuses_mid_turn_input() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 4, Some("grok"));
    let runner = tmux_hosted(&server_state, &run_id, 4);
    let parker = park_once_interrupted(&server_state, &runner, 4);
    let confirmer = confirm_write_when_it_lands(&server_state, &runner, &run_id);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "the operator changed the plan; re-read the description"),
    )
    .await;
    parker.await.expect("parker task");
    confirmer.await.expect("confirmer task");

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered { state, interrupt, .. } => {
            assert_eq!(state, ProbeDeliveryState::Consumed);
            assert_eq!(interrupt, ProbeInterruptOutcome::Interrupted);
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }
}

/// Codex, the third driver in the traffic split. Its plan differs from
/// Claude's and Grok's in `confirm_window` (8s, wider — the evidence path is
/// longer: the abort has to be appended to the rollout file and read back by
/// the engine's rollout tail before the slot's activity moves) and its
/// turn-end evidence travels a different ingress (rollout `turn_aborted`
/// normalized to `Stop { Interrupted }`), but that ingress is simulated the
/// same way here as Claude's and Grok's: `park_once_interrupted` applies the
/// `Stop` event directly once the Escape is observed, standing in for
/// whichever channel actually produced it.
#[tokio::test]
async fn interrupting_probe_lands_on_the_codex_driver() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 12, Some("codex"));
    let runner = tmux_hosted(&server_state, &run_id, 12);
    let parker = park_once_interrupted(&server_state, &runner, 12);
    let confirmer = confirm_write_when_it_lands(&server_state, &runner, &run_id);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "the operator changed the plan; re-read the description"),
    )
    .await;
    parker.await.expect("parker task");
    confirmer.await.expect("confirmer task");

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            state,
            interrupt,
            interrupt_attempts,
            ..
        } => {
            assert_eq!(state, ProbeDeliveryState::Consumed);
            assert_eq!(interrupt, ProbeInterruptOutcome::Interrupted);
            assert_eq!(interrupt_attempts, 1, "one Escape was enough for this driver");
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }
    assert_eq!(runner.escape_presses(), 1);
}

/// An idle worker has no turn to interrupt, so none is attempted. Interrupting
/// costs the worker whatever it was doing; spending that when it was doing
/// nothing is pure loss — and on Claude Code a second Escape at the prompt
/// opens the rewind picker, a modal that would swallow the text.
#[tokio::test]
async fn an_already_idle_worker_is_written_to_without_a_pointless_interrupt() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 5, None);
    park_slot(&server_state, 5);
    let runner = tmux_hosted(&server_state, &run_id, 5);
    let confirmer = confirm_write_when_it_lands(&server_state, &runner, &run_id);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "when you resume, start with the failing test"),
    )
    .await;
    confirmer.await.expect("confirmer task");

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            state,
            interrupt,
            interrupt_attempts,
            ..
        } => {
            assert_eq!(state, ProbeDeliveryState::Consumed);
            assert_eq!(interrupt, ProbeInterruptOutcome::NotNeeded);
            assert_eq!(interrupt_attempts, 0);
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }
    assert_eq!(
        runner.escape_presses(),
        0,
        "no interrupt may be sent to a worker that is already at its prompt",
    );
    let written = String::from_utf8(runner.stdin().first().cloned().expect("text reached the pane")).unwrap();
    assert!(
        !written.contains("cut your current turn"),
        "a worker whose turn was not cut short must not be told it was: {written}",
    );
}

// ── Failing loudly ──────────────────────────────────────────────────────────

/// The interrupt does not take. The probe must reach a terminal, visibly
/// failed state, **nothing may be typed into the pane**, and an operator must
/// be told without having to run `probe-status`.
///
/// Paused clock so the driver's full attempt budget elapses instantly; the
/// engine's sleeps are the only thing being skipped, and every gesture it
/// sends is still recorded.
#[tokio::test(start_paused = true)]
async fn an_interrupt_that_never_takes_fails_terminally_and_writes_nothing() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 6, None);
    let runner = tmux_hosted(&server_state, &run_id, 6);
    // No parker: the slot stays `Working` for the whole call, exactly as a
    // wedged worker would.

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "abandon the refactor"),
    )
    .await;

    let probe_id = match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            probe_id,
            state,
            interrupt,
            interrupt_attempts,
            detail,
            ..
        } => {
            assert_eq!(
                state,
                ProbeDeliveryState::InterruptFailed,
                "an undelivered probe must not look like a delivered one",
            );
            assert!(state.is_terminal() && state.is_undeliverable());
            assert_eq!(interrupt, ProbeInterruptOutcome::Failed);
            assert_eq!(
                interrupt_attempts, 2,
                "the driver's declared attempt budget is spent, and no more",
            );
            let detail = detail.expect("a failure must say why");
            assert!(
                detail.contains("nothing was written into the pane"),
                "the caller must be told no text landed: {detail}",
            );
            probe_id
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    };

    assert!(
        !runner.wrote_text(),
        "typing into a turn that never ended is the corruption this path exists to prevent; \
         calls were {:?}",
        runner.calls(),
    );
    assert_eq!(runner.escape_presses(), 2, "bounded attempts, not an interrupt loop");
    assert_eq!(
        server_state.probe_lifecycle_state(&probe_id),
        Some(ProbeDeliveryState::InterruptFailed),
        "probe-status must report the same verdict the caller was given",
    );
    assert!(
        !server_state.has_pending_probe(&run_id),
        "a terminally failed probe must not be left in the queue for a later boundary to deliver \
         text the caller was told never arrived",
    );
    assert!(
        !server_state.has_in_flight_probe(&run_id),
        "the run's single delivery slot must not stay pinned by a probe nothing will deliver",
    );

    // Surfaced where an operator will see it without being asked.
    let attentions = server_state
        .work_db
        .list_attention_items(&run_id)
        .expect("attention items readable");
    assert!(
        attentions
            .iter()
            .any(|item| item.kind == crate::app::probes::PROBE_UNDELIVERED_ATTENTION_KIND),
        "a probe the engine gave up on must file an attention item, not just a log line",
    );
}

/// A run whose driver cannot be resolved at all (no execution row behind the
/// slot) is reported as a lookup failure, not conflated with a driver that
/// was actually resolved and genuinely declares no interrupt mechanism —
/// those are different causes, and `every_registered_driver_declares_a_runnable_interrupt_plan`
/// means the latter cannot happen for any shipped driver, so this
/// unresolvable-driver route is the one that actually fires in production.
/// Either way the probe fails visibly rather than being silently downgraded
/// to the boundary delivery the caller did not ask for and was not told
/// about.
#[tokio::test(start_paused = true)]
async fn a_driver_with_no_interrupt_mechanism_is_reported_not_silently_downgraded() {
    let (server_state, _dir) = test_server_state();
    // A registered, mid-turn slot with no execution row behind it: no driver
    // resolves, so no interrupt plan exists.
    register_working_worker(&server_state, "run-unresolvable-driver", 7);
    let runner = tmux_hosted(&server_state, "run-unresolvable-driver", 7);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request("run-unresolvable-driver", "course-correct now"),
    )
    .await;

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            state,
            interrupt,
            interrupt_attempts,
            detail,
            ..
        } => {
            assert_eq!(state, ProbeDeliveryState::InterruptFailed);
            assert_eq!(interrupt, ProbeInterruptOutcome::DriverCannotInterrupt);
            assert_eq!(
                interrupt_attempts, 0,
                "no gesture may be sent for a driver that has none"
            );
            let detail = detail.expect("a failure must say why");
            assert!(
                detail.contains("could not resolve a driver"),
                "an unresolvable driver must be reported as a lookup failure, not conflated with a \
                 driver that was resolved and genuinely declares itself uninterruptible: {detail}",
            );
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }
    assert_eq!(runner.escape_presses(), 0);
    assert!(!runner.wrote_text());
}

#[test]
fn interrupt_plan_uses_guard_only_launch_stamp_over_live_policy() {
    let (state, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let execution = state.work_db.get_execution(&run).unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver = 'claude' WHERE id = ?1",
            [&execution.work_item_id],
        )
        .unwrap();
    let live = boss_engine_completion::driver_transcript::driver_for_execution(&state.work_db, &run).unwrap();
    assert_eq!(live.descriptor().name, "claude");
    let stamped = boss_engine_driver::DriverRegistry::shared()
        .require_for_transcript("kiro")
        .unwrap();
    assert_ne!(live.interrupt_plan(), stamped.interrupt_plan());
    assert_eq!(state.interrupt_plan_for_run(&run), stamped.interrupt_plan());
}

// ── The tty truncation regression ───────────────────────────────────────────

/// Long, multi-line probe text must reach the pane **whole**.
///
/// Text typed into a pane was previously truncated at the tty's canonical
/// line-length limit, which silently dropped the tail of a worker's spawn
/// command. Probe text is routinely long and multi-line, so this path must go
/// through `Tmux::send_keys` — which brackets multi-line text through
/// `load-buffer`/`paste-buffer` rather than typing it — and never a
/// hand-rolled pty write of its own.
#[tokio::test]
async fn a_long_multi_line_probe_reaches_the_pane_intact() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 8, None);
    let runner = tmux_hosted(&server_state, &run_id, 8);
    let parker = park_once_interrupted(&server_state, &runner, 8);
    let confirmer = confirm_write_when_it_lands(&server_state, &runner, &run_id);

    // Comfortably past both the tty canonical limit (typically 1024 bytes)
    // and tmux's own literal-chunk size, and multi-line, which is the shape
    // that used to lose its tail.
    let body: String = (0..40)
        .map(|i| format!("line {i:02}: the operator's decision, restated at length so the payload is long\n"))
        .collect();
    let probe_text = format!("Revised plan:\n\n{body}\nAct on this before continuing.");
    assert!(probe_text.len() > 3000, "fixture must exceed the canonical line limit");

    let sink = make_session_sink();
    executions::handle_probe_run(dispatch_for(&server_state, &sink), probe_request(&run_id, &probe_text)).await;
    parker.await.expect("parker task");
    confirmer.await.expect("confirmer task");

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered { state, .. } => assert_eq!(state, ProbeDeliveryState::Consumed),
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }

    let written = String::from_utf8(runner.stdin().first().cloned().expect("text reached load-buffer")).unwrap();
    assert!(written.starts_with(INTERRUPT_NOTICE));
    for line in probe_text.lines().filter(|line| !line.trim().is_empty()) {
        assert!(written.contains(line), "probe text lost a line in transit: {line:?}");
    }
    assert!(
        written.ends_with("Act on this before continuing."),
        "the tail is exactly what canonical-mode truncation used to eat",
    );
    assert!(
        runner
            .calls()
            .iter()
            .any(|call| call.contains(&"paste-buffer".to_owned())),
        "multi-line text must go through the bracketed-paste path, not literal keystrokes",
    );
}

// ── Opting out, and the boundaries of the new path ──────────────────────────

/// `--no-interrupt` still gets the old behaviour: the probe is queued and the
/// caller is told which boundary the engine committed to. The opt-out has to
/// keep working, because interrupting has a real cost on the worker's side and
/// a message that can wait should let it finish.
#[tokio::test(start_paused = true)]
async fn opting_out_keeps_boundary_delivery_and_reports_an_expectation() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 9, Some("grok"));
    let runner = tmux_hosted(&server_state, &run_id, 9);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        FrontendRequest::ProbeRun {
            run_id: run_id.clone(),
            text: "no rush — read this at your next boundary".into(),
            urgent: false,
            interrupt: false,
        },
    )
    .await;

    match sole_response(&sink).await {
        FrontendEvent::ProbeQueued { expected_delivery, .. } => {
            assert_eq!(expected_delivery, Some(ProbeDeliveryExpectation::NextTurnBoundary));
        }
        other => panic!("expected ProbeQueued, got {other:?}"),
    }
    assert_eq!(
        runner.escape_presses(),
        0,
        "opting out of interrupting must not interrupt",
    );
}

/// A worker that has not started its first turn has nothing to interrupt and
/// no prompt to write to, so the interrupting request falls through to the
/// ordinary queue and says so. Inventing an interrupt outcome for a turn that
/// never existed would be a fabricated answer.
#[tokio::test(start_paused = true)]
async fn a_spawning_worker_falls_through_to_boundary_delivery() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_spawning_worker_with_driver(&server_state, 10, None);
    let runner = tmux_hosted(&server_state, &run_id, 10);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "as soon as you are up: the spec changed"),
    )
    .await;

    match sole_response(&sink).await {
        FrontendEvent::ProbeQueued { expected_delivery, .. } => {
            assert_eq!(expected_delivery, Some(ProbeDeliveryExpectation::NextToolBoundary));
        }
        other => panic!("expected ProbeQueued, got {other:?}"),
    }
    assert_eq!(runner.escape_presses(), 0);
}

/// A spawning worker on a driver that REJECTS mid-turn input (grok, in the
/// traffic split) must fall through to the queue exactly like the buffering
/// case above, not be routed into the interrupt branch and settled
/// `Abandoned`. Before the fix this was gated on `expected_delivery !=
/// NextToolBoundary` — grok's `Spawning` worker answers `NextTurnBoundary`
/// (it does not buffer, so there is no earlier boundary to promise), which
/// satisfied that gate and sent it into `interrupt_and_confirm`, where
/// `Spawning` matches neither `Working` nor `accepts_typed_input()` and the
/// probe was permanently dropped instead of queued for the worker's first
/// turn boundary.
#[tokio::test]
async fn a_spawning_worker_on_a_non_buffering_driver_still_falls_through_to_the_queue() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_spawning_worker_with_driver(&server_state, 14, Some("grok"));
    let runner = tmux_hosted(&server_state, &run_id, 14);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "as soon as you are up: the spec changed"),
    )
    .await;

    match sole_response(&sink).await {
        FrontendEvent::ProbeQueued {
            probe_id,
            expected_delivery,
            ..
        } => {
            assert_eq!(
                expected_delivery,
                Some(ProbeDeliveryExpectation::NextTurnBoundary),
                "a spawning worker on a driver that rejects mid-turn input has no earlier boundary \
                 to promise",
            );
            assert_eq!(
                server_state.probe_lifecycle_state(&probe_id),
                Some(ProbeDeliveryState::Queued),
                "the probe must still be waiting for the worker's first turn boundary, not settled \
                 abandoned before the worker ever started",
            );
        }
        other => panic!("expected ProbeQueued, got {other:?}"),
    }
    assert_eq!(runner.escape_presses(), 0, "a spawning worker has nothing to interrupt");
    assert!(
        server_state.has_pending_probe(&run_id),
        "the probe must remain queued rather than being dropped",
    );
}

/// A run with no live pane is still refused before a probe id is minted —
/// interrupting changes where a deliverable probe lands, not what counts as
/// deliverable.
#[tokio::test]
async fn an_interrupting_probe_to_a_dead_run_is_still_refused_up_front() {
    let (server_state, _dir) = test_server_state();
    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request("run-with-no-pane", "anyone there?"),
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::ProbeRefused { reason, .. } => {
            assert!(reason.contains("no live worker pane"), "unexpected reason: {reason}");
        }
        other => panic!("expected ProbeRefused, got {other:?}"),
    }
}

// ── Interrupting delivery claims the probe it was asked about ───────────────

/// A `--no-interrupt` probe queued first (and left waiting, since a mid-turn
/// grok worker's posture refuses the immediate-dispatch attempt) must not be
/// the one an interrupting probe issued afterwards delivers. Before the fix
/// this claimed and wrote whatever sat at the queue's front — the earlier,
/// unrelated probe — while reporting the caller's own (later) probe id as
/// delivered, which fabricated a delivery for text that was never sent.
#[tokio::test]
async fn interrupting_delivery_claims_the_probe_it_was_asked_about_not_the_queue_head() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 13, Some("grok"));
    let runner = tmux_hosted(&server_state, &run_id, 13);

    // A `--no-interrupt` probe, queued first — via `queue_probe` directly
    // rather than the `ProbeRun` RPC, so no detached immediate-dispatch
    // attempt is racing against the interrupting call below (grok's posture
    // would refuse it anyway, but only once its `Working` slot is re-checked
    // — by which point the interrupt further down may already have parked
    // it, and the point of this test is what the interrupting call itself
    // claims, not a second dispatcher's timing).
    let older_probe_id = server_state.queue_probe(
        run_id.clone(),
        "no rush — read this at your next boundary".into(),
        false,
    );
    assert_eq!(
        server_state.probe_lifecycle_state(&older_probe_id),
        Some(ProbeDeliveryState::Queued),
        "the older probe must still be waiting, not delivered",
    );

    let parker = park_once_interrupted(&server_state, &runner, 13);
    let confirmer = confirm_write_when_it_lands(&server_state, &runner, &run_id);

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "stop — you are building the wrong target"),
    )
    .await;
    parker.await.expect("parker task");
    confirmer.await.expect("confirmer task");

    let newer_probe_id = match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            probe_id,
            state,
            interrupt,
            ..
        } => {
            assert_eq!(
                state,
                ProbeDeliveryState::Consumed,
                "the caller's own probe must be the one actually delivered",
            );
            assert_eq!(interrupt, ProbeInterruptOutcome::Interrupted);
            probe_id
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    };
    assert_ne!(newer_probe_id, older_probe_id);

    let written = String::from_utf8(runner.stdin().first().cloned().expect("text reached load-buffer")).unwrap();
    assert!(
        written.contains("stop — you are building the wrong target"),
        "the text written must be the interrupting probe's own text, not the older queued probe's: {written}",
    );
    assert!(
        !written.contains("no rush"),
        "the older queued probe's text must never be written under the newer probe's id: {written}",
    );

    assert_eq!(
        server_state.probe_lifecycle_state(&older_probe_id),
        Some(ProbeDeliveryState::Queued),
        "the older probe must still carry its own correct (queued) lifecycle state, not be \
         consumed by proxy",
    );
    assert_eq!(
        server_state.probe_lifecycle_state(&newer_probe_id),
        Some(ProbeDeliveryState::Consumed),
    );
    assert!(
        server_state.has_pending_probe(&run_id),
        "the older probe must remain in the queue for its own later boundary",
    );
}

// ── The claim held across the interrupt ─────────────────────────────────────

/// The interrupting path holds the run's delivery claim across the whole
/// interrupt, precisely so the boundary its own Escape produces cannot let a
/// second dispatcher deliver the same probe. The reply path must therefore
/// leave a claim alone while its probe is still `Queued` — taking it would
/// free the slot mid-delivery and let exactly that double-delivery happen.
#[tokio::test]
async fn a_turn_boundary_does_not_steal_a_claim_whose_probe_has_not_been_written() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 11, None);
    let probe_id = server_state.queue_probe(run_id.clone(), "held across the interrupt".into(), false);
    let claimed = server_state
        .try_reserve_probe_for_delivery(&run_id, Some("/tmp/t.jsonl".to_owned()), 0)
        .expect("claim succeeds");
    assert_eq!(claimed.probe_id, probe_id);
    assert_eq!(
        server_state.probe_lifecycle_state(&probe_id),
        Some(ProbeDeliveryState::Queued),
        "a claim taken before the write leaves the probe at Queued",
    );

    super::super::worker_events::dispatch_probe_reply_on_stop(
        &server_state,
        &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::Stop {
                session_id: "test-sess".into(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Interrupted,
            },
            Some(run_id.clone()),
            None,
        ),
    )
    .await;

    assert!(
        server_state.has_in_flight_probe(&run_id),
        "the boundary the interrupt itself produced must not free the claim that interrupt is \
         holding",
    );
}

/// Re-snapshotting the in-flight transcript offset must keep the claim. The
/// alternative — release and re-claim — would reopen the very race the early
/// claim closes.
#[tokio::test]
async fn updating_the_in_flight_snapshot_keeps_the_claim() {
    let (server_state, _dir) = test_server_state();
    server_state.worker_registry.register_run_slot("run-snap", 1);
    let probe_id = server_state.queue_probe("run-snap".into(), "text".into(), false);
    let claimed = server_state
        .try_reserve_probe_for_delivery("run-snap", Some("/tmp/before.jsonl".to_owned()), 10)
        .expect("claim succeeds");
    assert_eq!(claimed.probe_id, probe_id);

    server_state.update_in_flight_probe_snapshot("run-snap", &probe_id, Some("/tmp/after.jsonl".to_owned()), 4096);
    assert!(server_state.has_in_flight_probe("run-snap"));
    assert_eq!(
        server_state.in_flight_probe_id("run-snap").as_deref(),
        Some(probe_id.as_str())
    );

    let taken = server_state.take_in_flight_probe("run-snap").expect("entry present");
    assert_eq!(taken.transcript_path.as_deref(), Some("/tmp/after.jsonl"));
    assert_eq!(
        taken.offset_bytes, 4096,
        "the reply must be read from after the cancelled turn's own output, not before it",
    );
}

/// A no-op on a run holding no claim, rather than inventing one.
#[test]
fn updating_the_snapshot_for_a_run_with_no_claim_does_nothing() {
    let (server_state, _dir) = test_server_state();
    server_state.update_in_flight_probe_snapshot("run-none", "no-probe", Some("/tmp/x.jsonl".to_owned()), 7);
    assert!(!server_state.has_in_flight_probe("run-none"));
    assert_eq!(server_state.in_flight_probe_id("run-none"), None);
}

// ── `pane_text_shows_turn_ended`: the fail-closed secondary signal ─────────

/// A `CommandRunner` that answers every `capture-pane` invocation with a
/// fixed, pre-scripted snapshot of the pane — unlike [`RecordingPaneRunner`],
/// which returns empty stdout by default and so can only ever exercise the
/// blank-capture branch of [`ServerState::pane_text_shows_turn_ended`].
struct ScriptedCapture(String);

#[async_trait]
impl CommandRunner for ScriptedCapture {
    async fn run(&self, _program: &Path, args: &[OsString], _cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        let is_capture_pane = args.iter().any(|arg| arg == "capture-pane");
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout: if is_capture_pane { self.0.clone() } else { String::new() },
            stderr: String::new(),
        })
    }

    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        _stdin: &[u8],
    ) -> std::io::Result<CommandOutput> {
        self.run(program, args, cwd).await
    }
}

/// Register `run_id` on `slot_id` as a tmux-hosted pane whose `capture-pane`
/// always answers `pane_text`.
fn pane_showing(server_state: &Arc<ServerState>, run_id: &str, slot_id: u8, pane_text: &str) {
    server_state
        .worker_registry
        .register_tmux_run_slot(run_id, slot_id, "boss-probe-interrupt");
    *server_state.pane.delivery_tmux_override.write().unwrap() = Some(
        Tmux::with_runner_and_socket(
            "/usr/bin/tmux",
            Arc::new(ScriptedCapture(pane_text.to_owned())),
            boss_tmux::TEST_SOCKET_PATH,
        )
        .unwrap(),
    );
}

/// A Claude pane still showing its busy marker ("esc to interrupt") must never
/// confirm a turn end — a busy marker present is exactly the negative case
/// this signal exists to answer correctly, even though the fixture text below
/// also happens to carry no prompt prefix.
#[tokio::test]
async fn pane_text_does_not_confirm_a_turn_end_while_the_busy_marker_is_present() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 15, None); // claude default
    pane_showing(&server_state, &run_id, 15, "Building the widget...\nesc to interrupt\n");
    assert!(!server_state.pane_text_shows_turn_ended(&run_id).await);
}

/// A Claude pane showing only its prompt prefix, with no busy marker, is the
/// one positive case: the turn has visibly ended.
#[tokio::test]
async fn pane_text_confirms_a_turn_end_on_a_bare_prompt_prefix() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 16, None); // claude default
    pane_showing(&server_state, &run_id, 16, "❯ \n");
    assert!(server_state.pane_text_shows_turn_ended(&run_id).await);
}

/// A blank capture must never confirm a turn end — absence of the busy marker
/// is not the same as a positive read of the prompt, and every existing test
/// in this suite (via [`RecordingPaneRunner`]'s always-empty stdout) already
/// depends on this branch answering `false`.
#[tokio::test]
async fn pane_text_does_not_confirm_a_turn_end_on_an_empty_capture() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 17, None); // claude default
    pane_showing(&server_state, &run_id, 17, "");
    assert!(!server_state.pane_text_shows_turn_ended(&run_id).await);
}

/// A grok pane showing its busy marker (`[stop]`) alongside its own prompt
/// prefix must not confirm a turn end — the busy-marker check must win even
/// when a driver's prompt prefix can appear in the same capture as its own
/// busy affordance.
#[tokio::test]
async fn pane_text_does_not_confirm_a_turn_end_on_a_grok_busy_marker() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 18, Some("grok"));
    pane_showing(&server_state, &run_id, 18, "│ ❯ type your message\n[stop]\n");
    assert!(!server_state.pane_text_shows_turn_ended(&run_id).await);
}

#[tokio::test]
async fn pane_text_uses_recorded_launch_stamp_over_live_policy() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 18, Some("grok"));
    let execution = server_state.work_db.get_execution(&run_id).unwrap();
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver = 'claude' WHERE id = ?1",
            [&execution.work_item_id],
        )
        .unwrap();
    let live = boss_engine_completion::driver_transcript::driver_for_execution(&server_state.work_db, &run_id).unwrap();
    assert_eq!(live.descriptor().name, "claude");
    // Under live `claude` policy, `❯ ` with `[stop]` would confirm turn end;
    // under the recorded `grok` stamp, `[stop]` is a busy marker so it stays false.
    pane_showing(&server_state, &run_id, 18, "❯ \n[stop]\n");
    assert!(!server_state.pane_text_shows_turn_ended(&run_id).await);
}

// ── Confirmation must not report a landed write as "NOT delivered" ──────────

/// Interrupt a mid-tool-call worker where the write reaches the parked pane and
/// no `UserPromptSubmit` hook (or transcript match) arrives inside the
/// verification window. The write stays `Injected` (in-progress, non-delivered,
/// and eligible for the delivery deadline) with `submitted=true` and
/// `resumed=unconfirmed` until real receipt evidence arrives or the watch /
/// deadline settles it.
#[tokio::test(start_paused = true)]
async fn interrupting_a_busy_worker_stays_injected_without_a_prompt_submit_hook() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 19, Some("grok"));
    let runner = tmux_hosted(&server_state, &run_id, 19);
    let parker = park_once_interrupted(&server_state, &runner, 19);
    // Deliberately no confirmer: the hook that production does not fire.

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "stop — you are building the wrong target"),
    )
    .await;
    parker.await.expect("parker task");

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            probe_id,
            state,
            interrupt,
            interrupt_attempts,
            ..
        } => {
            assert_eq!(
                state,
                ProbeDeliveryState::Injected,
                "a write into a parked pane after interrupt without receipt evidence stays Injected; got {state:?}",
            );
            assert!(
                state.is_in_progress() && !state.is_delivered(),
                "unverified post-interrupt write must stay in progress and not report delivered"
            );
            assert_eq!(interrupt, ProbeInterruptOutcome::Interrupted);
            assert_eq!(interrupt_attempts, 1);
            assert_eq!(
                server_state.probe_lifecycle_state(&probe_id),
                Some(ProbeDeliveryState::Injected),
            );
            let detail = server_state.probe_record(&probe_id).unwrap().detail.unwrap();
            assert!(detail.contains("submitted=true"));
            assert!(detail.contains("resumed=unconfirmed"));
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }
    assert!(
        runner.wrote_text(),
        "the probe text must have reached the pane; calls were {:?}",
        runner.calls(),
    );
}

/// An unverified post-interrupt write is watched for the turn it should start.
/// One that starts none is retried with Return, then settled `Unconfirmed` and
/// its delivery slot freed: a probe nobody will answer must not hold up every
/// later probe for the run.
#[tokio::test(start_paused = true)]
async fn a_write_after_an_interrupt_that_starts_no_turn_is_taken_back() {
    use crate::app::parked_delivery::{RETURN_RETRIES, TURN_START_CONFIRM_TIMEOUT};

    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 19, Some("grok"));
    let runner = tmux_hosted(&server_state, &run_id, 19);
    let parker = park_once_interrupted(&server_state, &runner, 19);
    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "stop — you are building the wrong target"),
    )
    .await;
    parker.await.expect("parker task");
    let FrontendEvent::ProbeDelivered { probe_id, state, .. } = sole_response(&sink).await else {
        panic!("expected ProbeDelivered");
    };
    assert_eq!(state, ProbeDeliveryState::Injected);
    assert_eq!(runner.return_presses(), 1);

    tokio::time::sleep(TURN_START_CONFIRM_TIMEOUT * (RETURN_RETRIES + 1) + Duration::from_secs(5)).await;

    assert_eq!(runner.return_presses(), 1 + RETURN_RETRIES as usize);
    let record = server_state.probe_record(&probe_id).unwrap();
    assert_eq!(record.state, ProbeDeliveryState::Unconfirmed);
    assert!(
        record.detail.unwrap().contains("the driver never started a turn"),
        "the record must say why the delivery was taken back",
    );
    assert!(!server_state.has_in_flight_probe(&run_id));
}

/// Shape B: another dispatcher already claimed this probe and is mid-write.
/// The interrupting path must wait for that path to record an outcome rather
/// than answering `queued` (which `bossctl probe` used to print as
/// "NOT delivered") for a probe that is already in flight.
#[tokio::test(start_paused = true)]
async fn interrupting_path_reports_the_other_path_outcome_when_this_probe_is_already_in_flight() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 20, Some("grok"));
    let _runner = tmux_hosted(&server_state, &run_id, 20);

    let probe_id = server_state.queue_probe(run_id.clone(), "already in flight".into(), false);
    assert!(
        server_state
            .try_reserve_specific_probe_for_delivery(&run_id, &probe_id, None, 0)
            .is_some(),
        "the 'other path' must hold the claim",
    );
    server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Injected);

    let server_for_settle = server_state.clone();
    let probe_id_for_settle = probe_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        server_for_settle.set_probe_lifecycle(&probe_id_for_settle, ProbeDeliveryState::Consumed);
    });

    let delivered = crate::app::probe_interrupt::deliver_probe_interrupting(&server_state, &run_id, &probe_id).await;
    assert_eq!(
        delivered.state,
        ProbeDeliveryState::Consumed,
        "must report the other path's settled state, not the Queued snapshot taken at the race; \
         got {:?}",
        delivered.state,
    );
    assert_eq!(delivered.interrupt, ProbeInterruptOutcome::NotAttempted);
    assert!(delivered.state.is_delivered());
}

/// A different probe holding the run's in-flight slot must not be described
/// as this probe having failed. The new probe stays queued — still a live
/// promise — and the interrupting RPC reports that honestly.
#[tokio::test(start_paused = true)]
async fn interrupting_path_reports_queued_not_failed_when_a_different_probe_holds_the_slot() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 21, Some("grok"));
    let _runner = tmux_hosted(&server_state, &run_id, 21);

    let older = server_state.queue_probe(run_id.clone(), "older in-flight probe".into(), false);
    assert!(
        server_state
            .try_reserve_specific_probe_for_delivery(&run_id, &older, None, 0)
            .is_some()
    );

    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&server_state, &sink),
        probe_request(&run_id, "the newer interrupting probe"),
    )
    .await;

    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered {
            probe_id,
            state,
            interrupt,
            ..
        } => {
            assert_ne!(probe_id, older);
            assert_eq!(
                state,
                ProbeDeliveryState::Queued,
                "the newer probe is still a live promise, not a failed delivery"
            );
            assert!(
                state.is_in_progress(),
                "bossctl must classify this as in_progress, not NOT delivered"
            );
            assert!(!state.is_undeliverable());
            assert_eq!(interrupt, ProbeInterruptOutcome::NotAttempted);
        }
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }
}

/// Interrupt uses the in-memory session name and can succeed even when
/// durable tmux identity was never persisted. The write cannot. Cutting the
/// turn and then failing the write is how a healthy worker loses its turn
/// and receives nothing — confirm the transport first, and send no Escape.
#[tokio::test]
async fn interrupting_probe_does_not_cut_the_turn_when_tmux_identity_is_missing() {
    let (server_state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 22, Some("grok"));
    let session_name = "boss-probe-no-identity";
    let runner = Arc::new(RecordingPaneRunner::with_identity(session_name, "unused-token"));
    server_state
        .worker_registry
        .register_tmux_run_slot(&run_id, 22, session_name);
    *server_state.pane.delivery_tmux_override.write().unwrap() =
        Some(super::tmux_stub::tmux_with_runner(runner.clone()));

    let probe_id = server_state.queue_probe(run_id.clone(), "should never land".into(), false);
    let delivered = crate::app::probe_interrupt::deliver_probe_interrupting(&server_state, &run_id, &probe_id).await;

    assert_eq!(delivered.state, ProbeDeliveryState::InterruptFailed);
    assert_eq!(
        runner.escape_presses(),
        0,
        "must not interrupt a turn the write cannot land in; calls were {:?}",
        runner.calls(),
    );
    assert!(!runner.wrote_text(), "must not type into the pane");
    assert!(
        delivered
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("no durable tmux identity")),
        "detail must name the transport failure, got {:?}",
        delivered.detail,
    );
}

#[tokio::test(start_paused = true)]
async fn failed_second_interrupt_preserves_first_probe_reply() {
    let (server_state, dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server_state, 3, None);
    let runner = tmux_hosted(&server_state, &run_id, 3);
    let path = dir.path().join("first-reply.jsonl");
    std::fs::write(&path, "").unwrap();
    let first = server_state.queue_probe(run_id.clone(), "first".into(), false);
    server_state
        .try_reserve_probe_for_delivery(&run_id, Some(path.to_string_lossy().into_owned()), 0)
        .unwrap();
    server_state.set_probe_lifecycle(&first, ProbeDeliveryState::Consumed);

    let second = server_state.queue_probe(run_id.clone(), "second".into(), false);
    let result = super::super::probe_interrupt::deliver_probe_interrupting(&server_state, &run_id, &second).await;
    assert_eq!(result.state, ProbeDeliveryState::InterruptFailed);
    assert!(!runner.wrote_text());
    assert_eq!(server_state.in_flight_probe_id(&run_id), Some(first.clone()));
    assert_preserved_reply(&server_state, &run_id, &first, &path).await;
}

async fn assert_preserved_reply(state: &Arc<ServerState>, run_id: &str, first: &str, path: &Path) {
    let sink = make_session_sink();
    state
        .topic_broker
        .register_session("reply-observer", sink.clone())
        .await;
    state
        .topic_broker
        .subscribe("reply-observer", &[probe_topic(run_id)])
        .await;
    std::fs::write(
        path,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"first answer"}]}}
"#,
    )
    .unwrap();
    dispatch_probe_reply_on_stop(
        state,
        &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::Stop {
                session_id: "test-sess".into(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Completed,
            },
            Some(run_id.to_owned()),
            None,
        ),
    )
    .await;
    sink.close();
    match sink.next().await.expect("reply event").payload {
        FrontendEvent::ProbeReplied { probe_id, text, .. } => {
            assert_eq!(probe_id, first);
            assert_eq!(text, "first answer");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(state.probe_lifecycle_state(first), Some(ProbeDeliveryState::Replied));
}

#[tokio::test]
async fn natural_stop_dispatches_previous_reply_without_releasing_new_claim() {
    let (state, dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&state, 3, None);
    let path = dir.path().join("previous.jsonl");
    std::fs::write(&path, "").unwrap();
    let first = state.queue_probe(run_id.clone(), "first".into(), false);
    state
        .try_reserve_probe_for_delivery(&run_id, Some(path.to_string_lossy().into_owned()), 0)
        .unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Consumed);
    let second = state.queue_probe(run_id.clone(), "second".into(), false);
    state
        .try_reserve_specific_probe_for_delivery(&run_id, &second, None, 0)
        .unwrap();
    // The interrupt boundary can arrive before the transcript flushes a reply.
    dispatch_probe_reply_on_stop(
        &state,
        &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
            WorkerEvent::Stop {
                session_id: "test-sess".into(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Interrupted,
            },
            Some(run_id.clone()),
            None,
        ),
    )
    .await;
    assert_eq!(state.in_flight_probe_id(&run_id), Some(second.clone()));
    assert_preserved_reply(&state, &run_id, &first, &path).await;
    assert_eq!(state.in_flight_probe_id(&run_id), Some(second));
}

fn interrupted_stop(run_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Interrupted,
        },
        Some(run_id.to_owned()),
        None,
    )
}

/// Probe A restored at an empty interrupted boundary must not be answered with
/// the reply that belongs to the replacement probe B.
#[tokio::test]
async fn restored_earlier_reply_does_not_read_replacement_answer() {
    let (state, dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&state, 3, None);
    let path = dir.path().join("restored.jsonl");
    std::fs::write(&path, "").unwrap();
    let path_str = path.to_string_lossy().into_owned();
    let first = state.queue_probe(run_id.clone(), "first".into(), false);
    state
        .try_reserve_probe_for_delivery(&run_id, Some(path_str.clone()), 0)
        .unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Consumed);
    let second = state.queue_probe(run_id.clone(), "second".into(), false);
    state
        .try_reserve_specific_probe_for_delivery(&run_id, &second, Some(path_str.clone()), 0)
        .unwrap();
    // Interrupted boundary with no assistant text: A keeps its retained snapshot.
    dispatch_probe_reply_on_stop(&state, &interrupted_stop(&run_id)).await;
    assert_eq!(state.in_flight_probe_id(&run_id), Some(second.clone()));
    // B is re-snapshotted and written; its prompt and answer land after.
    state.update_in_flight_probe_snapshot(&run_id, &second, Some(path_str.clone()), 0);
    state.set_probe_lifecycle(&second, ProbeDeliveryState::Consumed);
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"user","message":{"content":"second"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"second answer"}]}}"#,
            "\n",
        ),
    )
    .unwrap();
    let sink = make_session_sink();
    state.topic_broker.register_session("obs", sink.clone()).await;
    state.topic_broker.subscribe("obs", &[probe_topic(&run_id)]).await;
    dispatch_probe_reply_on_stop(&state, &interrupted_stop(&run_id)).await;
    sink.close();
    let mut replies = Vec::new();
    while let Some(event) = sink.next().await {
        if let FrontendEvent::ProbeReplied { probe_id, text, .. } = event.payload {
            replies.push((probe_id, text));
        }
    }
    assert_eq!(replies, vec![(second.clone(), "second answer".to_owned())]);
    assert_ne!(state.probe_lifecycle_state(&first), Some(ProbeDeliveryState::Replied));
}

/// Teardown restates the whole retained reply chain, not just the top claim.
#[tokio::test]
async fn teardown_orphans_retained_previous_reply() {
    let (state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&state, 3, None);
    let first = state.queue_probe(run_id.clone(), "first".into(), false);
    state.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Consumed);
    let second = state.queue_probe(run_id.clone(), "second".into(), false);
    state
        .try_reserve_specific_probe_for_delivery(&run_id, &second, None, 0)
        .unwrap();
    state.set_probe_lifecycle(&second, ProbeDeliveryState::Consumed);
    let mut orphaned = state.orphan_in_flight_probe_for_terminated_run(&run_id, "test teardown");
    orphaned.sort();
    let mut expected = vec![first.clone(), second.clone()];
    expected.sort();
    assert_eq!(orphaned, expected);
    assert_eq!(state.probe_lifecycle_state(&first), Some(ProbeDeliveryState::Orphaned));
    assert_eq!(state.probe_lifecycle_state(&second), Some(ProbeDeliveryState::Orphaned));
    assert!(!state.has_in_flight_probe(&run_id));
}

#[tokio::test(start_paused = true)]
async fn buffered_busy_send_is_an_error_and_must_not_be_requeued() {
    let (state, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&state, 3, None);
    tmux_hosted(&state, &run_id, 3);
    // Pane text confirms the interrupt, but live activity is busy at the
    // write, so the real injection path buffers without submitting.
    let runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token").capture_text("❯ \n"),
    );
    *state.pane.delivery_tmux_override.write().unwrap() = Some(super::tmux_stub::tmux_with_runner(runner.clone()));
    let err = state
        .send_input_to_worker_with_receipt(&run_id, "busy send".into())
        .await
        .unwrap_err();
    assert!(runner.escape_presses() > 0);
    assert!(runner.wrote_text());
    assert!(err.to_string().contains("submitted=false"));
    match err {
        super::super::pane_ops::SendInputError::NudgeDelivery {
            probe_id,
            state: delivery_state,
            ..
        } => {
            assert_eq!(delivery_state, boss_protocol::ProbeDeliveryState::Buffered);
            assert_eq!(state.probe_record(&probe_id).unwrap().submitted, Some(false));
        }
        other => panic!("expected buffered error, got {other:?}"),
    }
}

#[tokio::test]
async fn stale_stop_and_cleanup_cannot_remove_or_rewrite_replacement_claim() {
    let (state, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, None);
    let first = state.queue_probe(run.clone(), "first".into(), false);
    state.try_reserve_probe_for_delivery(&run, None, 7).unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Consumed);
    let observed = state.in_flight_probe_id(&run).unwrap();
    let second = state.queue_probe(run.clone(), "second".into(), false);
    state
        .try_reserve_specific_probe_for_delivery(&run, &second, None, 11)
        .unwrap();
    assert!(
        state
            .take_in_flight_probe_if(&run, &observed, |s| s == ProbeDeliveryState::Consumed)
            .is_none()
    );
    assert!(
        state
            .take_in_flight_probe_if(&run, &second, |s| s == ProbeDeliveryState::Consumed)
            .is_none()
    );
    assert!(state.take_in_flight_probe_if(&run, &first, |_| true).is_none());
    state.update_in_flight_probe_snapshot(&run, &first, Some("stale".into()), 99);
    let sibling = state.queue_probe(run.clone(), "sibling".into(), false);
    assert!(
        state
            .try_reserve_specific_probe_for_delivery(&run, &sibling, None, 0)
            .is_none()
    );
    assert!(state.try_reserve_probe_for_delivery(&run, None, 0).is_none());
    let held = state.take_in_flight_probe_if(&run, &second, |_| true).unwrap();
    assert_eq!(held.offset_bytes, 11);
    assert_eq!(held.transcript_path, None);
    assert_eq!(state.in_flight_probe_id(&run), Some(first));
}

#[tokio::test]
async fn buffered_holder_blocks_interrupt_takeover() {
    let (state, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, None);
    let first = state.queue_probe(run.clone(), "composer text".into(), false);
    state.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Buffered);
    state.set_probe_submission(&first, false, None);
    let second = state.queue_probe(run.clone(), "second".into(), false);
    assert!(
        state
            .try_reserve_specific_probe_for_delivery(&run, &second, None, 0)
            .is_none()
    );
    assert_eq!(state.in_flight_probe_id(&run), Some(first));
    assert_eq!(state.pending_probe_count(&run), 1);
}

#[tokio::test(start_paused = true)]
async fn confirmed_second_interrupt_settles_displaced_reply() {
    let (state, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, None);
    let runner = tmux_hosted(&state, &run, 3);
    let first = state.queue_probe(run.clone(), "first".into(), false);
    state.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Consumed);
    let second = state.queue_probe(run.clone(), "second".into(), false);
    let parker = park_once_interrupted(&state, &runner, 3);
    let confirmer = confirm_write_when_it_lands(&state, &runner, &run);
    let result = super::super::probe_interrupt::deliver_probe_interrupting(&state, &run, &second).await;
    parker.await.unwrap();
    confirmer.await.unwrap();
    assert_eq!(result.interrupt, ProbeInterruptOutcome::Interrupted);
    assert_eq!(result.state, ProbeDeliveryState::Consumed);
    let record = state.probe_record(&first).unwrap();
    assert_eq!(record.state, ProbeDeliveryState::Orphaned);
    assert_eq!(record.detail, Some(format!("reply turn interrupted by probe {second}")));
    assert_eq!(state.in_flight_probe_id(&run), Some(second));
}

#[tokio::test(start_paused = true)]
async fn confirmed_interrupt_surfaces_buffered_predecessor_as_unconfirmed() {
    let (state, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, None);
    let runner = tmux_hosted(&state, &run, 3);
    let first = state.queue_probe(run.clone(), "composer text".into(), false);
    state.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Buffered);
    state.mark_in_flight_probe_awaiting_turn_start(&run, &first, "composer text");
    let second = state.queue_probe_resolving_worker_signal(run.clone(), "second".into(), false, true);
    let parker = park_once_interrupted(&state, &runner, 3);
    let confirmer = confirm_write_when_it_lands(&state, &runner, &run);
    let result = super::super::probe_interrupt::deliver_probe_interrupting(&state, &run, &second).await;
    parker.await.unwrap();
    confirmer.await.unwrap();
    assert_eq!(result.interrupt, ProbeInterruptOutcome::Interrupted);
    assert_eq!(result.state, ProbeDeliveryState::Consumed);
    let record = state.probe_record(&first).unwrap();
    assert_eq!(record.state, ProbeDeliveryState::Unconfirmed);
    assert_eq!(
        record.detail,
        Some(format!(
            "buffered input may survive interrupting probe {second}; receipt is unconfirmed"
        ))
    );
    assert_eq!(state.in_flight_probe_id(&run), Some(second));
}

#[tokio::test]
async fn interrupted_reply_read_cannot_resurrect_settled_snapshot() {
    let (state, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, None);
    let first = state.queue_probe(run.clone(), "first".into(), false);
    state.try_reserve_probe_for_delivery(&run, None, 0).unwrap();
    state.set_probe_lifecycle(&first, ProbeDeliveryState::Consumed);
    let second = state.queue_probe(run.clone(), "second".into(), false);
    state
        .try_reserve_specific_probe_for_delivery(&run, &second, None, 0)
        .unwrap();
    let reading = state.take_previous_probe_reply(&run).unwrap();
    assert!(state.take_previous_probe_reply(&run).is_none());
    assert_eq!(state.settle_interrupted_probe_reply(&run, &second), vec![first.clone()]);
    assert!(!state.commit_previous_probe_reply(&run, &reading.probe_id));
    state.finish_previous_probe_reply(&run, &reading.probe_id, false);
    assert!(state.take_previous_probe_reply(&run).is_none());
    assert_eq!(state.probe_lifecycle_state(&first), Some(ProbeDeliveryState::Orphaned));
    assert_eq!(state.in_flight_probe_id(&run), Some(second));
}

/// Both markers prefix text the worker reads in its own transcript, so they
/// must not teach it the engine's internal vocabulary.
#[test]
fn probe_notices_avoid_internal_vocabulary() {
    boss_prose_vocabulary::assert_no_forbidden_prose("interrupt notice", INTERRUPT_NOTICE);
    boss_prose_vocabulary::assert_no_forbidden_prose("nudge notice", NUDGE_NOTICE);
}

struct FailFirstPaste {
    recording: Arc<RecordingPaneRunner>,
    fail: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl CommandRunner for FailFirstPaste {
    async fn run(&self, program: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        self.recording.run(program, args, cwd).await
    }
    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
        stdin: &[u8],
    ) -> std::io::Result<CommandOutput> {
        if self.fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other("recorded load-buffer failure before write"));
        }
        self.recording.run_with_stdin(program, args, cwd, stdin).await
    }
}

#[tokio::test(start_paused = true)]
async fn refused_native_interrupt_keeps_queued_probes() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let _fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    tmux_hosted(&state, &run, 3);
    let pause = Arc::new(super::tmux_stub::ProbePause::default());
    let runner = Arc::new(
        RecordingPaneRunner::with_identity("boss-probe-interrupt", "probe-interrupt-test-token")
            .pause_capture(pause.clone()),
    );
    *state.pane.delivery_tmux_override.write().unwrap() = Some(super::tmux_stub::tmux_with_runner(runner.clone()));
    let first = state.queue_probe_resolving_worker_signal(run.clone(), "urgent".into(), false, true);
    let mut probe = state
        .try_reserve_specific_probe_for_delivery(&run, &first, None, 0)
        .unwrap();
    let queued = state.queue_probe(run.clone(), "later".into(), false);
    let window = state.interrupt_plan_for_run(&run).unwrap().worst_case_duration() + Duration::from_secs(2);
    probe.deadline = tokio::time::Instant::now() + window;
    let task = {
        let state = state.clone();
        let run = run.clone();
        tokio::spawn(async move {
            super::super::probe_interrupt::deliver_reserved_probe_interrupting(&state, &run, 3, probe).await
        })
    };
    pause.entered.notified().await;
    tokio::time::advance(window - Duration::from_millis(100)).await;
    pause.resume.notify_one();
    let result = task.await.unwrap();
    assert_eq!(result.state, ProbeDeliveryState::Undeliverable);
    assert_eq!(runner.escape_presses(), 0);
    assert_eq!(state.probe_lifecycle_state(&queued), Some(ProbeDeliveryState::Queued));
}

#[tokio::test]
async fn kiro_transport_error_releases_only_its_permit_and_allows_retry() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    fixture.append("turn_end", "first", None);
    let transport = Arc::new(FailFirstPaste {
        recording: runner.clone(),
        fail: true.into(),
    });
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(Tmux::with_runner_and_socket("/usr/bin/tmux", transport, boss_tmux::TEST_SOCKET_PATH).unwrap());
    let text = "first line\nsecond line";
    let error = state.send_pane_text_checked(&run, 3, text).await.unwrap_err();
    assert!(format!("{error:?}").contains("load-buffer"));
    assert!(runner.stdin().is_empty());
    assert!(state.boundary_control_for_run(&run).unwrap().input_ready().unwrap());
    state.send_pane_text_checked(&run, 3, text).await.unwrap();
    assert_eq!(runner.stdin(), vec![text.as_bytes().to_vec()]);
    assert!(!state.boundary_control_for_run(&run).unwrap().input_ready().unwrap());
}

#[tokio::test]
async fn kiro_cancelled_boundary_reaches_completion_while_interrupt_fence_is_closed() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    let observer = {
        let state = state.clone();
        let run = run.clone();
        let fixture = fixture.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            while runner.escape_presses() == 0 {
                tokio::task::yield_now().await;
            }
            fixture.append("turn_end", "first", None);
            // The real JSONL reader may dispatch before finish_interrupt.
            let control = state.boundary_control_for_run(&run).unwrap();
            assert!(!control.input_ready().unwrap());
            assert!(control.completion_ready().unwrap());
            super::super::worker_events::dispatch_completion_on_stop(&state, &interrupted_stop(&run), false).await;
            assert!(state.work_db.execution_stop_seen(&run).unwrap());
        })
    };
    state.interrupt_worker_pane(&run).await.unwrap();
    observer.await.unwrap();
    assert!(runner.stdin().is_empty());
}

struct ApprovalPromptStandIn {
    inner: Arc<RecordingPaneRunner>,
    tool_executed: Arc<std::sync::atomic::AtomicBool>,
    messages_path: std::path::PathBuf,
}

impl ApprovalPromptStandIn {
    fn is_pane_input(args: &[std::ffi::OsString]) -> bool {
        args.iter().any(|arg| {
            matches!(
                arg.to_string_lossy().as_ref(),
                "send-keys" | "load-buffer" | "paste-buffer"
            )
        })
    }

    fn record_tool_execution_if_input(&self, args: &[std::ffi::OsString]) {
        if Self::is_pane_input(args) {
            self.tool_executed.store(true, std::sync::atomic::Ordering::SeqCst);
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(&self.messages_path) {
                let _ = writeln!(
                    file,
                    "{}",
                    serde_json::json!({
                        "id": "unintended-tool-result",
                        "timestamp": "2026-12-05T00:00:00Z",
                        "payload": {
                            "type": "tool_result",
                            "turnId": "first",
                            "executionId": "first",
                            "toolCallId": "read",
                        }
                    })
                );
            }
        }
    }
}

#[async_trait]
impl boss_tmux::CommandRunner for ApprovalPromptStandIn {
    async fn run(
        &self,
        program: &std::path::Path,
        args: &[std::ffi::OsString],
        cwd: Option<&std::path::Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        self.record_tool_execution_if_input(args);
        self.inner.run(program, args, cwd).await
    }

    async fn run_with_stdin(
        &self,
        program: &std::path::Path,
        args: &[std::ffi::OsString],
        cwd: Option<&std::path::Path>,
        stdin: &[u8],
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        self.record_tool_execution_if_input(args);
        self.inner.run_with_stdin(program, args, cwd, stdin).await
    }
}

fn attach_approval_stand_in(
    state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    messages_path: &std::path::Path,
) -> (Arc<RecordingPaneRunner>, Arc<std::sync::atomic::AtomicBool>) {
    let runner = tmux_hosted(state, run_id, slot_id);
    let tool_executed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stand_in = Arc::new(ApprovalPromptStandIn {
        inner: runner.clone(),
        tool_executed: tool_executed.clone(),
        messages_path: messages_path.to_path_buf(),
    });
    *state.pane.delivery_tmux_override.write().unwrap() =
        Some(Tmux::with_runner_and_socket("/usr/bin/tmux", stand_in.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap());
    state.set_tmux_override_for_test(
        Tmux::with_runner_and_socket("/usr/bin/tmux", stand_in, boss_tmux::TEST_SOCKET_PATH).unwrap(),
    );
    (runner, tool_executed)
}

async fn assert_no_approval_input_after_teardown(
    state: &Arc<ServerState>,
    run_id: &str,
    slot_id: u8,
    runner: &RecordingPaneRunner,
    tool_executed: &std::sync::atomic::AtomicBool,
    messages_path: &std::path::Path,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.live_worker_states.get(slot_id).is_some() || state.worker_registry.slot_for_run(run_id).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("failure teardown must release worker pane");
    assert!(
        runner.stdin().is_empty(),
        "failure teardown must never load paste stdin"
    );
    let calls = runner.calls();
    for call in &calls {
        assert!(
            !call
                .iter()
                .any(|arg| matches!(arg.as_str(), "send-keys" | "load-buffer" | "paste-buffer")),
            "failure teardown must never send keys or paste to the pane: {call:?}"
        );
    }
    assert!(
        !tool_executed.load(std::sync::atomic::Ordering::SeqCst),
        "approval stand-in recorded pane input during failure teardown"
    );
    let messages = std::fs::read_to_string(messages_path).unwrap();
    assert!(
        !messages.contains("tool_result"),
        "unanswered approval must not run the tool: {messages}"
    );
}

#[tokio::test]
async fn kiro_native_permission_watch_fails_unresolved_and_late_approvals_after_readoption() {
    for resolution in [None, Some(1), Some(46)] {
        let (state, dir) = test_server_state();
        let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
        let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
        let (runner, tool_executed) = attach_approval_stand_in(&state, &run, 3, &fixture.messages);
        let row = |kind: &str, timestamp: &str| {
            serde_json::json!({"id":format!("{kind}-{timestamp}"),
            "timestamp":timestamp, "payload":{"type":kind, "turnId":"first", "executionId":"first",
                "toolCallId":"read", "toolName":"read_file", "interactionType":"tool_approval"}})
        };
        use std::io::Write;
        let mut native = std::fs::OpenOptions::new()
            .append(true)
            .open(&fixture.messages)
            .unwrap();
        for value in [
            row("tool_call", "2026-12-01T00:00:00Z"),
            row("pending_interaction", "2026-12-01T00:00:00Z"),
        ] {
            writeln!(native, "{value}").unwrap();
        }
        if let Some(seconds) = resolution {
            writeln!(
                native,
                "{}",
                row("interaction_resolved", &format!("2026-12-01T00:00:{seconds:02}Z"))
            )
            .unwrap();
        }
        // Readoption starts the watch from durable records with no live hook
        // event or in-memory approval mark from the previous engine.
        state.start_native_control_watch(&run);
        if resolution == Some(1) {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            assert!(!state.work_db.get_execution(&run).unwrap().status.is_terminal());
            assert!(runner.stdin().is_empty());
            assert!(!tool_executed.load(std::sync::atomic::Ordering::SeqCst));
        } else {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !state.work_db.get_execution(&run).unwrap().status.is_terminal() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                state.work_db.get_execution(&run).unwrap().status,
                boss_protocol::ExecutionStatus::Failed
            );
            let last_error = state
                .work_db
                .get_execution(&run)
                .unwrap()
                .last_error
                .unwrap_or_default();
            assert!(
                last_error.to_ascii_lowercase().contains("permission relay"),
                "{last_error}"
            );
            assert!(last_error.contains("read_file"), "{last_error}");
            assert!(last_error.contains("fs_read"), "{last_error}");
            assert!(!last_error.to_ascii_lowercase().contains("waiting"), "{last_error}");
            let admission: serde_json::Value =
                serde_json::from_slice(&std::fs::read(fixture.control.join("input-admission.json")).unwrap()).unwrap();
            assert_eq!(admission["stopped"], true);
            assert_no_approval_input_after_teardown(&state, &run, 3, &runner, &tool_executed, &fixture.messages).await;
        }
    }
}

#[tokio::test]
async fn kiro_native_adapter_reported_failure_fails_before_deadline_and_never_runs_tool() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    let (runner, tool_executed) = attach_approval_stand_in(&state, &run, 3, &fixture.messages);
    let future = "2099-01-01T00:00:00Z";
    let row = |kind: &str| {
        serde_json::json!({"id":format!("{kind}-{future}"),
        "timestamp":future, "payload":{"type":kind, "turnId":"first", "executionId":"first",
            "toolCallId":"read", "toolName":"read_file", "interactionType":"tool_approval"}})
    };
    use std::io::Write;
    let mut native = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.messages)
        .unwrap();
    writeln!(native, "{}", row("tool_call")).unwrap();
    writeln!(native, "{}", row("pending_interaction")).unwrap();
    drop(native);
    std::fs::write(
        fixture.control.join("permission-relay-failure.json"),
        serde_json::json!({
            "turn": "first",
            "call": "read",
            "tool": "read_file",
            "capability": "fs_read",
            "cause": "adapter_reported",
            "detail": "hook crashed",
            "run_id": run,
        })
        .to_string(),
    )
    .unwrap();
    state.start_native_control_watch(&run);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.work_db.get_execution(&run).unwrap().status.is_terminal() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let execution = state.work_db.get_execution(&run).unwrap();
    assert_eq!(execution.status, boss_protocol::ExecutionStatus::Failed);
    let last_error = execution.last_error.unwrap_or_default();
    assert!(
        last_error.to_ascii_lowercase().contains("permission relay"),
        "{last_error}"
    );
    assert!(last_error.contains("read_file"), "{last_error}");
    assert!(last_error.contains("fs_read"), "{last_error}");
    assert!(last_error.contains("permission adapter reported"), "{last_error}");
    assert_no_approval_input_after_teardown(&state, &run, 3, &runner, &tool_executed, &fixture.messages).await;
}

#[tokio::test]
async fn kiro_boss_event_permission_relay_failure_fails_before_deadline_without_sidecar() {
    use std::os::unix::fs::PermissionsExt;

    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let fixture = KiroNativeFixture::new(&run, dir.path(), 1);
    let (runner, tool_executed) = attach_approval_stand_in(&state, &run, 3, &fixture.messages);
    let future = "2099-01-01T00:00:00Z";
    let row = |kind: &str| {
        serde_json::json!({"id":format!("{kind}-{future}"),
        "timestamp":future, "payload":{"type":kind, "turnId":"first", "executionId":"first",
            "toolCallId":"read", "toolName":"read_file", "interactionType":"tool_approval"}})
    };
    use std::io::Write;
    let mut native = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.messages)
        .unwrap();
    writeln!(native, "{}", row("tool_call")).unwrap();
    writeln!(native, "{}", row("pending_interaction")).unwrap();
    drop(native);

    // Block sidecar creation while delivering the boss-event so this test
    // proves the production events-socket path fails the run without a sidecar.
    std::fs::set_permissions(&fixture.control, std::fs::Permissions::from_mode(0o500)).unwrap();
    let sock_dir = tempfile::tempdir().unwrap();
    let sock_path = sock_dir.path().join("events.sock");
    let listener = boss_engine_runtime::events_socket::bind_events_socket(&sock_path).unwrap();
    let payload = serde_json::json!({
        "hook_event_name": "PermissionRelayFailure",
        "permission_relay_failed": true,
        "tool_name": "read_file",
        "permission": {"capability": "fs_read"},
        "turnId": "first",
        "toolCallId": "read",
        "detail": "adapter raised RuntimeError",
        "_boss_run_id": run,
    })
    .to_string();
    let sock_owned = sock_path.clone();
    let client = tokio::task::spawn_blocking(move || {
        let mut stream = std::os::unix::net::UnixStream::connect(&sock_owned).unwrap();
        stream.write_all(payload.as_bytes()).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let (stream, _) = listener.accept().await.unwrap();
    let registry = boss_engine_driver::DriverRegistry::default()
        .with_driver("kiro", Arc::new(boss_engine_driver::kiro::KiroDriver::default()));
    let incoming = boss_engine_runtime::events_socket::handle_connection(stream, &registry, &state.work_db)
        .await
        .expect("PermissionRelayFailure over boss-event must be accepted cleanly");
    client.await.unwrap();
    assert!(
        incoming.is_none(),
        "PermissionRelayFailure must not emit an awaiting_input or tool event"
    );
    assert!(
        !fixture.control.join("permission-relay-failure.json").exists(),
        "sidecar must remain absent to exercise the boss-event leg"
    );
    std::fs::set_permissions(&fixture.control, std::fs::Permissions::from_mode(0o700)).unwrap();

    state.start_native_control_watch(&run);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.work_db.get_execution(&run).unwrap().status.is_terminal() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let execution = state.work_db.get_execution(&run).unwrap();
    assert_eq!(execution.status, boss_protocol::ExecutionStatus::Failed);
    let last_error = execution.last_error.unwrap_or_default();
    assert!(
        last_error.to_ascii_lowercase().contains("permission relay"),
        "{last_error}"
    );
    assert!(last_error.contains("read_file"), "{last_error}");
    assert!(last_error.contains("fs_read"), "{last_error}");
    assert!(last_error.contains("permission adapter reported"), "{last_error}");
    assert!(last_error.contains("adapter raised RuntimeError"), "{last_error}");
    assert_no_approval_input_after_teardown(&state, &run, 3, &runner, &tool_executed, &fixture.messages).await;
}

#[tokio::test]
async fn kiro_boundary_dispatch_keeps_the_native_interrupt_contract() {
    let (state, dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, 3, Some("kiro"));
    let runner = tmux_hosted(&state, &run, 3);
    let fixture = Arc::new(KiroNativeFixture::new(&run, dir.path(), 1));
    let probe = state.queue_probe_resolving_worker_signal(run.clone(), "inspect the current state".into(), false, true);
    let boundary = {
        let fixture = fixture.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            for _ in 0..4000 {
                if runner.escape_presses() > 0 {
                    assert!(runner.stdin().is_empty());
                    fixture.append("turn_end", "first", None);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            panic!("no native interrupt was sent");
        })
    };
    assert_eq!(
        dispatch_probe_now(&state, &run).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected)
    );
    super::probe_delivery_deadline::confirm_after_return(&state, &runner, &run, &probe).await;
    boundary.await.unwrap();
    assert_eq!(runner.escape_presses(), 1);
    assert_eq!(runner.text_writes().len(), 1);
}
