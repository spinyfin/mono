//! Test-only fixture controls and doubles operating on production runtime
//! and service types.
//!
//! This crate intentionally links the production variants of
//! `live-worker-state`, `dispatch`, `worker-settings`, `core:runtime`,
//! `execution-contracts`, `rpc-session-queue`, and `work-db` (no
//! `*_test_support` feature flags or aliases).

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
use boss_protocol::{
    FrontendEventEnvelope, ProposalKind, ProposalState, RequestExecutionInput, WorkExecution, WorkerActivity,
    WorkerEvent,
};
use boss_rpc_session_queue::frontend_metrics;
use boss_rpc_session_queue::session_queue::SessionSink;
use boss_work_db::{SubmitWorkerProposalInput, WorkDb};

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

/// Submit and assert an applied `PrCreated` proposal against a production [`WorkDb`].
pub fn report_pr_created(db: &WorkDb, execution_id: &str, pr_url: &str) {
    let execution = db.get_execution(execution_id).unwrap();
    let report = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &execution.work_item_id,
            kind: ProposalKind::PrCreated,
            payload_json: &serde_json::json!({"pr_url": pr_url}).to_string(),
            idempotency_key: "published-pr",
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        report.proposal.state,
        ProposalState::Applied,
        "{:?}",
        report.proposal.decision_reason
    );
}

/// Construct a production [`SessionSink`] with freshly registered frontend metrics.
pub fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let metrics = Arc::new(boss_metrics::Registry::new());
    frontend_metrics::register_metrics(&metrics);
    Arc::new(SessionSink::new(shutdown_tx, metrics))
}

/// Thin wrapper over a production [`SessionSink`] that dequeues via `next_laned`
/// while preserving response delivery acknowledgement.
pub struct ProductionSession<S = Arc<SessionSink>>(pub S);

impl<S: std::ops::Deref<Target = SessionSink> + Send + Sync> ProductionSession<S> {
    pub async fn next(&self) -> Option<FrontendEventEnvelope> {
        self.0.next_laned().await.map(|(_, envelope)| envelope)
    }

    pub fn close(&self) {
        self.0.close();
    }

    pub fn complete_response_delivery(&self, request: Option<&str>, delivered: bool) {
        self.0.complete_response_delivery(request, delivered);
    }
}
