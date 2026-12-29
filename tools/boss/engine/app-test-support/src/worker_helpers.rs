//! Shared worker registration and tmux identity fixtures.

use crate::{tmux_stub, worker_fixture::WorkerFixture};
use boss_engine_runtime::test_support::{
    create_test_chore_manual, create_test_product_with_repo, finish_run_worker_pane_alive, request_manual_execution,
};

/// Register `run_id` → `slot_id` and seed live state at
/// [`boss_protocol::WorkerActivity::Idle`] so
/// `send_pane_text_checked` / `send_input_to_worker`
/// accept typed input. Production spawn leaves activity at `Spawning`
/// until the first SessionStart/Stop; tests that only exercise the
/// pane-write path skip that lifecycle and park the worker at Idle.
pub fn register_idle_worker(server_state: &dyn WorkerFixture, run_id: &str, slot_id: u8) {
    use boss_protocol::WorkerActivity;
    server_state.worker_registry().register_run_slot(run_id, slot_id);
    server_state
        .live_worker_states()
        .register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    server_state
        .live_worker_states()
        .set_activity_for_test(slot_id, WorkerActivity::Idle);
    assert_eq!(
        server_state.live_worker_states().get(slot_id).unwrap().activity,
        WorkerActivity::Idle,
        "register_idle_worker precondition: slot must be Idle",
    );
}

/// Like [`register_idle_worker`], but also creates the production-shaped
/// execution row the pane-input liveness check resolves to find the driver's
/// foreground executable.
pub fn register_idle_worker_with_driver(server_state: &dyn WorkerFixture, slot_id: u8, driver: Option<&str>) -> String {
    let execution_id = execution_id_with_driver(server_state, driver);
    register_idle_worker(server_state, &execution_id, slot_id);
    execution_id
}

/// Give an execution the durable tmux identity (`work_runs.tmux_spawn_token`)
/// that `send_pane_text_checked`'s
/// tmux boundary now requires to validate a session before writing to it —
/// mirroring what `spawn_flow` records in production before any pane input
/// is possible. `session_name` must match what the test's mocked
/// [`tmux_stub::RecordingPaneRunner`] reports for `list-sessions`/
/// `show-environment` so the spawn-token comparison passes.
pub fn register_tmux_identity_for_test(
    server_state: &dyn WorkerFixture,
    execution_id: &str,
    session_name: &str,
    spawn_token: &str,
) {
    let db = server_state.work_db().as_ref();
    if db.list_runs(execution_id).unwrap().is_empty() {
        db.start_execution_run(execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .expect("start_execution_run for tmux identity fixture");
    }
    assert!(
        db.record_tmux_spawn_intent_for_execution(execution_id, boss_tmux::SERVER_LABEL, session_name, spawn_token)
            .expect("record_tmux_spawn_intent_for_execution"),
    );
    assert!(
        db.record_tmux_session_created_for_execution(execution_id, spawn_token, 4242)
            .expect("record_tmux_session_created_for_execution"),
    );
}

/// Point pane delivery at a live recording tmux session for `run_id` and
/// persist the matching spawn-token identity. Capture-pane is empty, so
/// parked writes settle unconfirmed unless the test confirms via a hook.
pub fn install_live_tmux_delivery(
    server_state: &dyn WorkerFixture,
    run_id: &str,
    slot_id: u8,
    session_name: &str,
) -> std::sync::Arc<tmux_stub::RecordingPaneRunner> {
    server_state
        .worker_registry()
        .register_tmux_run_slot(run_id, slot_id, session_name);
    register_tmux_identity_for_test(server_state, run_id, session_name, tmux_stub::TEST_SPAWN_TOKEN);
    let runner = std::sync::Arc::new(tmux_stub::RecordingPaneRunner::new(session_name));
    server_state.set_delivery_tmux(tmux_stub::tmux_with_runner(runner.clone()));
    runner
}

/// Like [`register_idle_worker`], but leaves activity at
/// [`boss_protocol::WorkerActivity::Working`] (a PreToolUse with no
/// balancing Stop). Used to assert the typed-input guard refuses
/// mid-turn injection.
pub fn register_working_worker(server_state: &dyn WorkerFixture, run_id: &str, slot_id: u8) {
    use boss_protocol::{WorkerActivity, WorkerEvent};
    server_state.worker_registry().register_run_slot(run_id, slot_id);
    server_state
        .live_worker_states()
        .register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    server_state.live_worker_states().apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    assert_eq!(
        server_state.live_worker_states().get(slot_id).unwrap().activity,
        WorkerActivity::Working,
        "register_working_worker precondition: slot must be Working",
    );
}

/// Seed a product → chore → execution chain so
/// `WorkDb::get_execution_driver_slug` resolves for the returned execution id,
/// and register that execution against `slot_id` as a **mid-turn** worker.
///
/// `driver` sets `tasks.driver`; `None` leaves it unset so the engine default
/// (`claude`) applies. This is the fixture the mid-turn pane-input decision
/// needs, because that decision reads the run's driver — a bare `run_id` with
/// no execution row resolves to no driver and fails closed, which is correct
/// behaviour but tests nothing about either driver.
pub fn register_working_worker_with_driver(
    server_state: &dyn WorkerFixture,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    let execution_id = execution_id_with_driver(server_state, driver);
    register_working_worker(server_state, &execution_id, slot_id);
    execution_id
}

/// Like [`register_working_worker_with_driver`], but leaves the slot at
/// [`boss_protocol::WorkerActivity::Spawning`] — a worker whose pane exists
/// but which has not reached a tool boundary yet. Used to pin which delivery
/// boundary the engine promises before a worker's first turn starts.
pub fn register_spawning_worker_with_driver(
    server_state: &dyn WorkerFixture,
    slot_id: u8,
    driver: Option<&str>,
) -> String {
    use boss_protocol::WorkerActivity;

    let execution_id = execution_id_with_driver(server_state, driver);
    server_state.worker_registry().register_run_slot(&execution_id, slot_id);
    server_state
        .live_worker_states()
        .register_spawn(slot_id, execution_id.clone(), "claude-opus-4-7", 0, None);
    assert_eq!(
        server_state.live_worker_states().get(slot_id).unwrap().activity,
        WorkerActivity::Spawning,
        "register_spawning_worker_with_driver precondition: slot must be Spawning",
    );
    execution_id
}

/// Seed a product → chore → execution chain whose `tasks.driver` is `driver`
/// (`None` leaves it unset so the engine default, `claude`, applies), and
/// return the execution id.
pub fn execution_id_with_driver(server_state: &dyn WorkerFixture, driver: Option<&str>) -> String {
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        server_state.work_db(),
        "probe-posture-product",
        Some("git@example.com:p.git"),
    );
    let chore =
        boss_engine_runtime::test_support::create_test_chore_manual(server_state.work_db(), product.id.clone(), "c");
    if let Some(driver) = driver {
        server_state
            .work_db()
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET driver = ?2 WHERE id = ?1",
                rusqlite::params![chore.id, driver],
            )
            .unwrap();
    }
    let execution = request_manual_execution(server_state.work_db(), chore.id.clone());
    // The pane-input boundary reads the *launched* driver
    // (`work_executions.driver`), which production freezes via
    // `record_execution_launch_config` right after the worker's pane
    // spawns — before any pane write can reach it. Mirror that here so
    // fixtures built before a pane exists behave like a real run.
    server_state
        .work_db()
        .record_execution_launch_config(
            &execution.id,
            driver.unwrap_or(boss_engine_effort::ENGINE_DEFAULT_DRIVER),
            "test-model",
            None,
        )
        .unwrap();
    execution.id
}

/// Put a parked worker back mid-turn, the way a long tool call does: a
/// `PreToolUse` with no balancing `Stop`.
pub fn resume_into_long_tool_call(server_state: &dyn WorkerFixture, slot_id: u8) {
    use boss_protocol::{WorkerActivity, WorkerEvent};
    server_state.live_worker_states().apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    assert_eq!(
        server_state.live_worker_states().get(slot_id).unwrap().activity,
        WorkerActivity::Working,
        "precondition: the slot must be mid-turn",
    );
}

pub fn seed_semantic_worker(server_state: &dyn WorkerFixture, slot_id: u8) -> (String, String) {
    let db = server_state.work_db().as_ref();
    let product = create_test_product_with_repo(db, "p", Some("git@example.com:p.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), "c");
    let execution = request_manual_execution(db, chore.id.clone());
    let (_exec, run) = db
        .start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    finish_run_worker_pane_alive(db, &execution.id, &run.id, Some("Spawned worker pane in slot 1."));
    server_state
        .live_worker_states()
        .register_spawn(slot_id, execution.id.clone(), "claude-opus-4-7", 4242, None);
    server_state.worker_registry().register_run_slot(&execution.id, slot_id);
    (execution.id, chore.id)
}

pub struct FixedPrDetector(pub boss_engine_completion::PrStatus);

#[async_trait::async_trait]
impl boss_engine_completion::PrDetector for FixedPrDetector {
    async fn detect_pr(&self, _: &str, _: &str) -> anyhow::Result<boss_engine_completion::PrStatus> {
        Ok(self.0.clone())
    }
}

pub fn register_idle_worker_handles(
    worker_registry: &boss_engine_runtime::worker_registry::WorkerRegistry,
    live_worker_states: &boss_engine_live_worker_state::LiveWorkerStateRegistry,
    run_id: &str,
    slot_id: u8,
) {
    use boss_protocol::WorkerActivity;
    worker_registry.register_run_slot(run_id, slot_id);
    live_worker_states.register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    live_worker_states.set_activity_for_test(slot_id, WorkerActivity::Idle);
    assert_eq!(
        live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Idle,
        "register_idle_worker precondition: slot must be Idle",
    );
}
