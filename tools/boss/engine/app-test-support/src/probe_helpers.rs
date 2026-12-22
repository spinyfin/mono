//! Shared recording-pane probe delivery fixtures.
use crate::prelude::*;
use crate::tmux_stub::RecordingPaneRunner;
use crate::worker_fixture::{ProbeFixture, WorkerFixture};
use crate::worker_helpers::register_tmux_identity_for_test;
use boss_protocol::{ProbeDeliveryState, WorkerEvent};
type RecordingTmux = RecordingPaneRunner;

/// Point `server_state`'s pane delivery at a recording tmux and register
/// `run_id` as a tmux-hosted pane on `slot_id`.
pub fn tmux_hosted(server_state: &dyn WorkerFixture, run_id: &str, slot_id: u8) -> Arc<RecordingTmux> {
    const SPAWN_TOKEN: &str = "probe-interrupt-test-token";
    let session_name = "boss-probe-interrupt";
    let runner = Arc::new(RecordingPaneRunner::with_identity(session_name, SPAWN_TOKEN));
    server_state
        .worker_registry()
        .register_tmux_run_slot(run_id, slot_id, session_name);
    if server_state.work_db().get_execution(run_id).is_ok() {
        register_tmux_identity_for_test(server_state, run_id, session_name, SPAWN_TOKEN);
    }
    server_state.set_delivery_tmux(crate::tmux_stub::tmux_with_runner(runner.clone()));
    runner
}

pub async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(
        sink.next().await.is_none(),
        "handler must send exactly one response, got a second",
    );
    response
}

pub fn probe_request(run_id: &str, text: &str) -> FrontendRequest {
    FrontendRequest::ProbeRun {
        run_id: run_id.to_owned(),
        text: text.to_owned(),
        urgent: false,
        interrupt: true,
    }
}

/// Park `slot_id` at its prompt, as the driver's turn-boundary signal would
/// once the interrupted turn actually unwinds.
pub fn park_slot(server: &dyn crate::worker_fixture::WorkerFixture, slot_id: u8) {
    park_registry(server.live_worker_states(), slot_id);
}

fn park_registry(registry: &boss_engine_live_worker_state::LiveWorkerStateRegistry, slot_id: u8) {
    registry.apply_event(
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
pub fn park_once_interrupted(
    server_state: &dyn crate::worker_fixture::WorkerFixture,
    runner: &Arc<RecordingTmux>,
    slot_id: u8,
) -> tokio::task::JoinHandle<()> {
    let registry = server_state.live_worker_states().clone();
    let runner = runner.clone();
    tokio::spawn(async move {
        for _ in 0..2000 {
            if runner.escape_presses() > 0 {
                park_registry(&registry, slot_id);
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
pub fn confirm_write_when_it_lands(
    server_state: &dyn ProbeFixture,
    runner: &Arc<RecordingTmux>,
    run_id: &str,
) -> tokio::task::JoinHandle<()> {
    let server_state = server_state.clone_probe_fixture();
    let runner = runner.clone();
    let run_id = run_id.to_owned();
    tokio::spawn(async move {
        for _ in 0..4000 {
            if let Some(written) = runner.stdin().first() {
                let prompt = String::from_utf8_lossy(written).into_owned();
                server_state
                    .dispatch_live_worker_state(&boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                        WorkerEvent::UserPromptSubmit {
                            session_id: "test-sess".into(),
                            prompt,
                        },
                        Some(run_id.clone()),
                        None,
                    ))
                    .await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("engine never wrote the probe text into the pane");
    })
}

pub async fn confirm_after_return(server: &dyn ProbeFixture, runner: &RecordingPaneRunner, run: &str, probe: &str) {
    for _ in 0..4000 {
        if runner.return_presses() > 0 {
            server
                .dispatch_live_worker_state(&boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                    WorkerEvent::UserPromptSubmit {
                        session_id: "test-sess".into(),
                        prompt: runner.last_paste(),
                    },
                    Some(run.into()),
                    None,
                ))
                .await;
        }
        if server.probe_lifecycle_state(probe) == Some(ProbeDeliveryState::Consumed) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("probe was never submitted: {}", server.probe_record_debug(probe));
}
