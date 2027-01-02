//! Test-only fixture controls and doubles operating on production runtime
//! and service types.
//!
//! The adapters here operate on the production variants of
//! `live-worker-state`, `dispatch`, `worker-settings`, `core:runtime`,
//! `execution-contracts`, `rpc-session-queue`, and `work-db`. The crate also
//! depends on `engine-test-support` for neutral helpers, which transitively
//! links the test-support variants of `core:runtime` and
//! `execution-contracts`. Those are distinct crate identities with their own
//! process globals.

pub mod execution_doubles;

use std::sync::Arc;

use anyhow::Result;
use boss_engine_dispatch::coordinator::{DrainOutcome, ExecutionCoordinator};
use boss_engine_dispatch::dispatch_inflight::DispatchReservation;
use boss_engine_driver::DriverRegistry;
use boss_engine_effort::ENGINE_DEFAULT_DRIVER;
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_runtime::events_socket::IncomingHookEvent;
use boss_engine_runtime::run_cost::RunCostCapture;
use boss_execution_contracts::DispatchAdmission;
use boss_protocol::{RequestExecutionInput, WorkExecution, WorkerActivity, WorkerEvent};

pub use execution_doubles::{AlwaysSucceedsCube, AlwaysSucceedsRunner, always_succeeds_cube, always_succeeds_runner};

/// Override `activity` on a production [`LiveWorkerStateRegistry`].
pub fn set_worker_activity(registry: &LiveWorkerStateRegistry, slot_id: u8, activity: WorkerActivity) {
    registry.__fixture_control().set_activity(slot_id, activity);
}

/// Override the recorded spawn timestamp on a production [`LiveWorkerStateRegistry`].
pub fn set_worker_spawn_time(registry: &LiveWorkerStateRegistry, slot_id: u8, epoch_secs: i64) {
    registry.__fixture_control().set_spawn_time(slot_id, epoch_secs);
}

/// Hold a production [`RunCostCapture`] in its transient-failure path while `blocked`.
pub fn set_run_cost_persist_blocked(capture: &RunCostCapture, blocked: bool) {
    capture.__fixture_control().set_persist_blocked(blocked);
}

/// Run one pass over the ready queue on a production [`ExecutionCoordinator`].
pub async fn drain_ready_queue(coordinator: &Arc<ExecutionCoordinator>) -> DrainOutcome {
    coordinator.__fixture_control().drain_ready_queue().await
}

/// Hold an in-flight dispatch reservation on a production [`ExecutionCoordinator`].
#[must_use = "dropping the reservation releases it"]
pub fn reserve_board_dispatch(
    coordinator: &Arc<ExecutionCoordinator>,
    execution: &WorkExecution,
) -> DispatchReservation {
    coordinator.__fixture_control().reserve_board_dispatch(execution)
}

/// Enter forced dispatch at the claim step on a production [`ExecutionCoordinator`].
pub async fn force_dispatch_at_claim(
    coordinator: &Arc<ExecutionCoordinator>,
    execution_id: &str,
    input: RequestExecutionInput,
    admission: DispatchAdmission,
) -> Result<()> {
    coordinator
        .__fixture_control()
        .force_dispatch_at_claim(execution_id, input, admission)
        .await
}

/// Fail the next claimed-status lookup on a production [`ExecutionCoordinator`],
/// consumed once before the database lookup.
pub fn fail_next_claimed_status_lookup(coordinator: &Arc<ExecutionCoordinator>, error: impl Into<String>) {
    coordinator.__fixture_control().fail_next_claimed_status_lookup(error);
}

/// Observe whether `build_info::init()` has been called in this process.
pub fn eager_init_called() -> bool {
    boss_worker_settings::build_info::__fixture_control().eager_init_called()
}

/// Reset the `build_info::init()` observation flag for a test.
pub fn reset_eager_init() {
    boss_worker_settings::build_info::__fixture_control().reset_eager_init();
}

/// Resolve an incoming hook event using the default registered driver and no peer pid.
pub fn hook_event(event: WorkerEvent, run_id: Option<String>, transcript_path: Option<String>) -> IncomingHookEvent {
    let driver = DriverRegistry::default()
        .require(ENGINE_DEFAULT_DRIVER)
        .expect("engine default driver is always registered");
    IncomingHookEvent::resolve(driver.as_ref(), event, run_id, transcript_path, None)
}

pub use boss_work_db_test_support::report_pr_created;

boss_execution_fixture_recipes::session_sink_adapter!(boss_rpc_session_queue, ProductionSession, {
    boss_rpc_session_queue::frontend_metrics::__fixture_test_registry()
});

pub mod merge_poller;
pub fn has_live_status_slot(manager: &boss_engine_runtime::live_status_loop::LiveStatusManager, slot: u8) -> bool {
    manager.__fixture_has_slot(slot)
}
pub fn handoff_config() -> (Arc<boss_engine_runtime::config::RuntimeConfig>, tempfile::TempDir) {
    boss_engine_app_test_support::handoff_config!(boss_engine_runtime)
}

// Compatibility vocabulary for external app suites; the underlying types are
// re-exports of the production runtime, never another runtime compilation.
pub use boss_engine_runtime::*;
mod runtime_compat;
pub use runtime_compat::{audit, board_invalidation_metrics, build_info, frontend_metrics, test_support};
mod extensions;
pub use extensions::*;

pub use boss_execution_fixture_recipes::stub_cube_client;
