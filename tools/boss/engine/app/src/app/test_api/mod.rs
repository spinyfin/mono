//! Narrow test-server API for independent app suites.
//!
//! [`TestServer`] wraps private [`super::ServerState`] and exposes clones of
//! shared `Arc` service handles under matching field names. Public signatures
//! never mention `ServerState`. Compiled on the production app library behind
//! `#[doc(hidden)]` and enforced test-only caller access
//! (`fixture_control_boundary_test`); fake credentials, tempfile constructors,
//! recipe forwarding, and helper-trait implementations stay under `cfg(test)`.
//!
//! Visibility convention for exposing items from private `crate::app::*` modules:
//! - Functions stay `pub(super)` in their production module and are exposed
//!   through thin forwarding wrappers (`wrap_rpc!` or `pub [async] fn`) in
//!   `test_api/handlers.rs`.
//! - Types, traits, and constants that cannot be wrapped are declared `pub`
//!   inside their private module (unreachable outside `test_api`) and
//!   re-exported with `pub use` from `test_api`.

mod conversation;
#[doc(inline)]
pub use conversation::*;
mod board_dispatch;
mod probe;
mod worker;
/// Fixture-only re-export of production `worker_routes` operations.
pub mod worker_routes;
mod worker_state;
mod worker_traits;
#[doc(inline)]
pub use board_dispatch::*;
#[cfg(test)]
pub(crate) mod fixtures;
mod handlers;
#[cfg(test)]
mod proposal_adapter;
#[cfg(test)]
pub mod proposal_fixtures;
#[cfg(test)]
pub mod proposal_prelude;
/// Fixture-only re-export of production `proposal_probes` operations.
pub mod proposal_probes;
/// Fixture-only re-export of production `proposal_server` operations.
pub mod proposal_server;
#[cfg(test)]
pub(in crate::app) mod socket_peer;
#[cfg(test)]
pub mod tmux_stub;

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use anyhow::Result;
use boss_engine_completion::WorkerCompletionHandler;
use boss_engine_completion::wait_registry::WaitRegistry;
use boss_engine_dispatch::coordinator::ExecutionCoordinator;
use boss_engine_live_status_runtime::live_status_loop::{DispatcherStats, TranscriptPathCache};
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_runtime::external_tracker::github_oauth::GitHubAuthController;
#[doc(inline)]
pub use boss_engine_runtime::worker_registry::WorkerRegistry;
use boss_event_bus::EventBus;
use boss_execution_contracts::ExecutionPublisher;
use boss_observation_contracts::ci_observations::CiObservations;
use boss_protocol::{EngineToAppRequest, EngineToAppResponse, FrontendRequest};
use boss_rpc_session_queue::session_queue::{SessionSink, TopicBroker};
use boss_work_db::WorkDb;
use tokio::net::UnixStream;

use super::ServerState;

#[doc(inline)]
pub use super::app_session::{APP_CHANNEL_UNHEALTHY_STREAK, AppSessionHandle};
#[doc(inline)]
pub use super::broker_publisher::BrokerExecutionPublisher;
#[doc(inline)]
pub use super::coordinator_chat::{CoordinatorChatSlot, CoordinatorRegistry};
#[doc(inline)]
pub use super::pane_ops::RetirePaneError;
#[doc(inline)]
pub use super::process_signals::{current_parent_pid, pid_is_alive};
#[doc(inline)]
pub use super::tmux_teardown::ServerStatePaneReleaser;
#[doc(inline)]
pub use super::{
    AppChannelHealth, AppChannelHealthSnapshot, Credentials, Dispatch, SendToAppError, ServerStateOverrides,
};
#[doc(inline)]
pub use crate::app::coordinator_handoff::PendingAuthorizationDelivery;
#[doc(inline)]
pub use crate::metrics_init;
#[doc(inline)]
pub use boss_engine_completion::PaneReleaseOutcome;
#[doc(inline)]
pub use boss_engine_design_docs::DesignDocsService;
#[doc(inline)]
pub use boss_engine_driver::AgentDriver;
#[doc(inline)]
pub use boss_engine_runtime::config::RuntimeConfig;
#[doc(inline)]
pub use boss_engine_runtime::events_socket::peer_pid;
#[doc(inline)]
pub use boss_engine_runtime::external_tracker::github_oauth::{GitHubAuthState, KeychainTokenStore};
#[doc(inline)]
pub use boss_engine_runtime::live_status_loop::TranscriptPathResolver;
#[doc(inline)]
pub use boss_engine_utils::token::constant_time_eq;
#[doc(inline)]
pub use boss_engine_worker_policy::RpcTier;
#[doc(inline)]
pub use boss_protocol::{
    ExecutionKind, ExecutionStatus, ProbeDeliveryState, ProbeResumeEvidence, ProposalKind, ProposalState,
    ReviewBatchPhase, TOPIC_WORKER_LIVE_STATES, WorkerProposal, work_product_topic,
};
#[doc(inline)]
pub use boss_rpc_handler_context::send_response;
#[doc(inline)]
pub use boss_rpc_session_queue::frontend_metrics;
#[doc(inline)]
pub use boss_rpc_session_queue::session_end;
#[doc(inline)]
pub use boss_rpc_session_queue::session_end::{SessionEndReason, read_error_is_peer_disconnect};
#[doc(inline)]
pub use boss_rpc_work_catalog::{ideas, products, projects};
#[doc(inline)]
pub use boss_work_db::{TaskStatus, WorkItem};
#[doc(inline)]
pub use serde_json::{Value, json};

#[cfg(test)]
pub use fixtures::*;
#[doc(inline)]
pub use handlers::handler_helpers::{
    METADATA_KEY_AUTOMATION_PAUSE_REASON, METADATA_KEY_AUTOMATION_PAUSED, METADATA_KEY_AUTOMATION_PAUSED_SINCE,
    METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT, METADATA_KEY_DISPATCH_PAUSE_ORIGIN, METADATA_KEY_DISPATCH_PAUSE_REASON,
    METADATA_KEY_DISPATCH_PAUSED, METADATA_KEY_DISPATCH_PAUSED_SINCE, TranscriptResolution, active_chore_run_id,
    active_to_todo_execution, build_chore_update_message, build_live_status_debug_report, duplicate_or_work_error,
    in_review_chore_execution, live_execution_for_task_id, load_automation_paused_state,
    load_dispatch_concurrency_limit, load_live_status_disabled_slots, persist_live_status_disabled_slots,
    resolve_transcript_for_tail, segment_to_wire, tail_lines_from_content,
};
#[doc(inline)]
pub use handlers::pane_ops::SlotOccupancy;
#[doc(inline)]
pub use handlers::probes::ProbeDispatchOutcome;
#[doc(inline)]
pub use handlers::process_signals::{register_app_session_trust_ok, resolve_status_actor};
#[doc(inline)]
pub use handlers::*;

/// Handles to pane delivery state. Field names mirror `ServerState::pane`.
#[derive(Clone)]
pub struct TestPane {
    pub delivery_tmux_override: Arc<std::sync::RwLock<Option<boss_tmux::Tmux>>>,
}

/// Handles to tmux health and preflight state. Field names mirror `ServerState::tmux`.
#[derive(Clone)]
pub struct TestTmux {
    pub health_issues: Arc<std::sync::RwLock<Vec<boss_protocol::EngineHealthIssue>>>,
    pub preflight: Arc<std::sync::RwLock<boss_engine_runtime::tmux_preflight::TmuxPreflight>>,
}

/// Coordinator configuration exposed to test suites. Field names mirror `ServerState::coordinator`.
#[derive(Clone, bon::Builder)]
#[builder(
    on(String, into),
    builder_type(vis = "pub(in crate::app)"),
    start_fn(vis = "pub(in crate::app)")
)]
/// Coordinator handles cloned from production `ServerState::coordinator`.
pub struct TestCoordinator {
    pub tmux_lock: Arc<tokio::sync::Mutex<()>>,
    pub history_import_lock: Arc<tokio::sync::Mutex<()>>,
    pub handoff_written: Arc<tokio::sync::Notify>,
    pub attached_spawn_token: Arc<std::sync::Mutex<Option<String>>>,
    pub reset_in_flight: Arc<std::sync::atomic::AtomicBool>,
    pub chat: Arc<std::sync::Mutex<CoordinatorRegistry>>,
    pub authorization_delivery_pending:
        Arc<std::sync::Mutex<crate::app::coordinator_handoff::AuthorizationDeliveryPendingMap>>,
    pub model: String,
}

/// Opaque server fixture holding clones of shared service handles under the
/// same field names as [`ServerState`], which stays private.
#[derive(Clone, bon::Builder)]
#[builder(
    on(String, into),
    builder_type(vis = "pub(in crate::app)"),
    start_fn(vis = "pub(in crate::app)")
)]
/// Opaque production `ServerState` facade. Field names match the private server; `inner` stays
/// crate-private. Fixture-only: shipped binaries must not construct or call this.
pub struct TestServer {
    pub work_db: Arc<WorkDb>,
    pub event_bus: Arc<EventBus>,
    pub topic_broker: Arc<TopicBroker>,
    pub metrics: Arc<boss_metrics::Registry>,
    pub publisher: Arc<dyn ExecutionPublisher>,
    pub work_revision: Arc<AtomicU64>,
    pub execution_coordinator: Arc<ExecutionCoordinator>,
    pub completion_handler: Arc<WorkerCompletionHandler>,
    pub live_worker_states: Arc<LiveWorkerStateRegistry>,
    pub app_channel_health: Arc<AppChannelHealth>,
    pub worker_registry: WorkerRegistry,
    pub ci_observations: CiObservations,
    pub github_auth: Arc<GitHubAuthController>,
    pub feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    pub wait_registry: Arc<WaitRegistry>,
    pub dispatcher_stats: Arc<DispatcherStats>,
    pub transcript_path_cache: Arc<TranscriptPathCache>,
    pub cube_resolution_error: Arc<std::sync::RwLock<Option<String>>>,
    pub pane: TestPane,
    pub tmux: TestTmux,
    pub coordinator: TestCoordinator,
    pub worker_pool_size: u8,
    pub automation_pool_size: u8,
    pub review_pool_size: u8,
    pub merge_detection_stall: Arc<boss_engine_merge_poller::DetectionStallSignal>,
    pub run_cost_capture: Arc<boss_engine_runtime::run_cost::RunCostCapture>,
    pub settings: Arc<boss_engine_runtime::settings::SettingsStore>,
    pub trunk_token_store: Arc<dyn super::trunk_auth::TrunkTokenSource>,
    pub trunk_client: boss_trunk_client::TrunkClient,
    pub live_status_manager: Arc<boss_engine_live_status_runtime::live_status_loop::LiveStatusManager>,
    pub tracker_credential_resolver:
        Arc<dyn boss_engine_runtime::external_tracker::credentials::TrackerCredentialResolver>,
    pub syspolicyd_health: Arc<boss_engine_runtime::syspolicyd_monitor::SyspolicydHealth>,
    pub dispatch_events: Arc<dyn boss_dispatch_events::DispatchEventSink>,
    pub dispatch_event_root: std::path::PathBuf,
    pub spawn_health: Arc<boss_engine_runtime::spawn_health::SpawnHealthTracker>,
    pub attachment_store: boss_engine_attachments::AttachmentStore,
    pub progression_launch_backoff: Arc<boss_engine_runtime::progression_sweep::LaunchBackoffSignal>,
    pub anthropic_api_key: Option<String>,
    pub cube_client: Arc<dyn boss_execution_contracts::CubeClient>,
    pub teardown_registry: Arc<boss_engine_completion::teardown_registry::TeardownRegistry>,
    pub utility_model: Arc<dyn boss_engine_utility_model::UtilityModel>,
    pub staged_unobserved_commands: Arc<boss_engine_completion::codex_unobserved_command::UnobservedCommandTracker>,
    pub hold_registry: Arc<boss_engine_completion::hold_registry::HoldRegistry>,
    pub agent_jsonl_progress_manager: Arc<boss_engine_runtime::agent_jsonl_progress::AgentJsonlProgressManager>,
    pub accepted_hook_seq: Arc<AtomicU64>,
    pub design_docs: Arc<boss_engine_design_docs::DesignDocsService>,
    pub pr_state_checker: Arc<dyn boss_work_db::PrStateChecker>,
    pub(in crate::app) inner: Arc<ServerState>,
}

#[cfg(test)]
pub use boss_engine_app_test_support::credentials::MemoryCredentialStore;

#[cfg(test)]
pub use boss_engine_app_test_fakes::proposal_fakes;
#[cfg(test)]
mod service_adapters;
#[cfg(test)]
pub use boss_engine_app_test_fakes::session_adapter;

#[cfg(test)]
pub fn test_credentials() -> Credentials {
    Credentials {
        github: Arc::new(MemoryCredentialStore::default()),
        trunk: Arc::new(MemoryCredentialStore::default()),
    }
}

/// Shared constructor used by remaining in-crate unit tests.
#[cfg(test)]
pub(in crate::app) fn build_server_state(
    mut overrides: ServerStateOverrides,
    credentials: Credentials,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let temp = boss_engine_app_test_support::server_config::prepare_server(&mut overrides.work_db);
    overrides
        .run_cost_capture
        .get_or_insert_with(|| Arc::new(boss_engine_runtime::run_cost::RunCostCapture::new()));
    let cfg = super::test_api::service_adapters::config_at(temp.path());
    let state = ServerState::new_arc_with_credentials(cfg, None, None, overrides, credentials).unwrap();
    (state, temp)
}

fn wrap_state(state: Arc<ServerState>) -> TestServer {
    TestServer {
        work_db: state.work_db.clone(),
        event_bus: state.event_bus.clone(),
        topic_broker: state.topic_broker.clone(),
        metrics: state.metrics.clone(),
        publisher: state.publisher.clone(),
        work_revision: state.work_revision.clone(),
        execution_coordinator: state.execution_coordinator.clone(),
        completion_handler: state.completion_handler.clone(),
        live_worker_states: state.live_worker_states.clone(),
        app_channel_health: state.app_channel_health.clone(),
        worker_registry: state.worker_registry.clone(),
        ci_observations: state.ci_observations.clone(),
        github_auth: state.github_auth.clone(),
        feature_flags: state.feature_flags.clone(),
        wait_registry: state.wait_registry.clone(),
        dispatcher_stats: state.dispatcher_stats.clone(),
        transcript_path_cache: state.transcript_path_cache.clone(),
        cube_resolution_error: state.cube_resolution_error.clone(),
        pane: TestPane {
            delivery_tmux_override: state.pane.delivery_tmux_override.clone(),
        },
        tmux: TestTmux {
            health_issues: state.tmux.health_issues.clone(),
            preflight: state.tmux.preflight.clone(),
        },
        coordinator: TestCoordinator {
            tmux_lock: state.coordinator.tmux_lock.clone(),
            history_import_lock: state.coordinator.history_import_lock.clone(),
            handoff_written: state.coordinator.handoff_written.clone(),
            attached_spawn_token: state.coordinator.attached_spawn_token.clone(),
            reset_in_flight: state.coordinator.reset_in_flight.clone(),
            chat: state.coordinator.chat.clone(),
            authorization_delivery_pending: state.coordinator.authorization_delivery_pending.clone(),
            model: state.coordinator.model.clone(),
        },
        worker_pool_size: state.worker_pool_size,
        automation_pool_size: state.automation_pool_size,
        review_pool_size: state.review_pool_size,
        merge_detection_stall: state.merge_detection_stall.clone(),
        run_cost_capture: state.run_cost_capture.clone(),
        settings: state.settings.clone(),
        trunk_token_store: state.trunk_token_store.clone(),
        trunk_client: state.trunk_client.clone(),
        live_status_manager: state.live_status_manager.clone(),
        tracker_credential_resolver: state.tracker_credential_resolver.clone(),
        syspolicyd_health: state.syspolicyd_health.clone(),
        dispatch_events: state.dispatch_events.clone(),
        dispatch_event_root: state.dispatch_event_root.clone(),
        spawn_health: state.spawn_health.clone(),
        attachment_store: boss_engine_attachments::AttachmentStore::at(state.attachment_store.root().to_path_buf()),
        progression_launch_backoff: state.progression_launch_backoff.clone(),
        anthropic_api_key: state.anthropic_api_key.clone(),
        cube_client: state.cube_client.clone(),
        teardown_registry: state.teardown_registry.clone(),
        utility_model: state.utility_model.clone(),
        staged_unobserved_commands: state.background.staged_unobserved_commands.clone(),
        hold_registry: state.hold_registry.clone(),
        agent_jsonl_progress_manager: state.agent_jsonl_progress_manager.clone(),
        accepted_hook_seq: state.accepted_hook_seq.clone(),
        design_docs: state.design_docs.clone(),
        pr_state_checker: state.pr_state_checker.clone(),
        inner: state,
    }
}

#[cfg(test)]
fn wrap(state: Arc<ServerState>, temp: tempfile::TempDir) -> (TestServer, tempfile::TempDir) {
    (wrap_state(state), temp)
}

impl TestServer {
    /// Configuration and credential-based opaque constructor.
    pub fn from_config_with_credentials(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> Result<Self> {
        let state = ServerState::new_arc_with_credentials(cfg, app_pid, control_token, overrides, credentials)?;
        Ok(wrap_state(state))
    }

    #[cfg(test)]
    pub fn new() -> (Self, tempfile::TempDir) {
        Self::with_overrides(ServerStateOverrides::default())
    }

    #[cfg(test)]
    pub fn with_overrides(overrides: ServerStateOverrides) -> (Self, tempfile::TempDir) {
        let (state, temp) = build_server_state(overrides, test_credentials());
        wrap(state, temp)
    }

    #[cfg(test)]
    pub fn with_credentials(overrides: ServerStateOverrides, credentials: Credentials) -> (Self, tempfile::TempDir) {
        let (state, temp) = build_server_state(overrides, credentials);
        wrap(state, temp)
    }

    #[cfg(test)]
    pub fn with_fakes() -> (Self, tempfile::TempDir) {
        Self::with_overrides(service_adapters::with_fakes())
    }

    /// Build over an already-configured [`RuntimeConfig`]. The caller keeps
    /// the `TempDir` that owns `cfg`'s database path.
    #[cfg(test)]
    pub fn from_config(cfg: Arc<RuntimeConfig>, overrides: ServerStateOverrides) -> Self {
        Self::from_config_with_pids(cfg, None, overrides)
    }

    #[cfg(test)]
    pub fn from_config_with_pids(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        overrides: ServerStateOverrides,
    ) -> Self {
        let state = ServerState::new_arc_with_credentials(cfg, app_pid, None, overrides, test_credentials()).unwrap();
        wrap_state(state)
    }

    /// Send an engine-to-app request on the registered app session and wait up to `wait` for the
    /// response. Errors if no session is registered or the wait expires.
    pub async fn send_to_app(
        &self,
        request: EngineToAppRequest,
        wait: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        self.inner.send_to_app(request, wait).await
    }

    /// Register the macOS-app session sink used by `send_to_app` and pane-attach RPCs.
    pub async fn register_app_session(&self, session_id: String, sink: Arc<SessionSink>) {
        self.inner.register_app_session(session_id, sink).await
    }

    /// Fixture-only forwarder of the production `deliver_app_response` operation. Shipped binaries
    /// must not call this.
    pub async fn deliver_app_response(&self, session_id: &str, request_id: &str, response: EngineToAppResponse) {
        self.inner.deliver_app_response(session_id, request_id, response).await
    }

    /// Fixture-only forwarder of the production `drop_app_session_if_matches` operation. Shipped
    /// binaries must not call this.
    pub async fn drop_app_session_if_matches(&self, session_id: &str) {
        self.inner.drop_app_session_if_matches(session_id).await
    }

    /// Production [`Dispatch`] over this server's shared `work_db`.
    pub fn dispatch_ctx(
        &self,
        sink: &Arc<SessionSink>,
        session_id: impl AsRef<str>,
        request_id: impl AsRef<str>,
    ) -> Dispatch {
        Dispatch::builder()
            .server_state(self.inner.clone())
            .work_db(self.work_db.clone())
            .sink(sink.clone())
            .session_id(session_id.as_ref())
            .request_id(request_id.as_ref())
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build()
    }

    /// [`dispatch_ctx`] with a snapshot query connection, matching the
    /// freshness tests that hold the shared writer while a handler reads.
    pub fn dispatch_ctx_with_query_connection(
        &self,
        sink: &Arc<SessionSink>,
        session_id: impl AsRef<str>,
        request_id: impl AsRef<str>,
    ) -> Dispatch {
        Dispatch::builder()
            .server_state(self.inner.clone())
            .work_db(Arc::new(self.work_db.query_connection().unwrap()))
            .sink(sink.clone())
            .session_id(session_id.as_ref())
            .request_id(request_id.as_ref())
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build()
    }

    /// Fixture-only forwarder of the production `dispatch_ctx_with_peer` operation. Shipped
    /// binaries must not call this.
    pub fn dispatch_ctx_with_peer(
        &self,
        sink: &Arc<SessionSink>,
        session_id: impl AsRef<str>,
        request_id: impl AsRef<str>,
        peer_pid: Option<libc::pid_t>,
    ) -> Dispatch {
        Dispatch::builder()
            .server_state(self.inner.clone())
            .work_db(self.work_db.clone())
            .sink(sink.clone())
            .session_id(session_id.as_ref())
            .request_id(request_id.as_ref())
            .maybe_peer_pid(peer_pid)
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build()
    }

    /// Fixture-only forwarder of the production `broker_publisher` operation. Shipped binaries must
    /// not call this.
    pub fn broker_publisher(&self) -> BrokerExecutionPublisher {
        BrokerExecutionPublisher::builder()
            .work_db(self.work_db.clone())
            .event_bus(self.event_bus.clone())
            .topic_broker(self.topic_broker.clone())
            .work_revision(self.work_revision.clone())
            .metrics(self.metrics.clone())
            .build()
    }

    /// Fixture-only forwarder of the production `authorize_rpc` operation. Shipped binaries must
    /// not call this.
    pub fn authorize_rpc(&self, tier: RpcTier, peer_pid: Option<libc::pid_t>) -> bool {
        self.inner.authorize_rpc(tier, peer_pid)
    }

    /// Fixture-only forwarder of the production `retire_pane` operation. Shipped binaries must not
    /// call this.
    pub async fn retire_pane(&self, slot_id: u8) -> Result<(), RetirePaneError> {
        self.inner.retire_pane(slot_id).await
    }

    /// Fixture-only forwarder of the production `pending_probe_count` operation. Shipped binaries
    /// must not call this.
    pub fn pending_probe_count(&self, run_id: &str) -> usize {
        self.inner.pending_probe_count(run_id)
    }

    /// Fixture-only forwarder of the production `set_boss_pid` operation. Shipped binaries must not
    /// call this.
    pub fn set_boss_pid(&self, pid: libc::pid_t) {
        self.inner.set_boss_pid(pid);
    }

    /// Fixture-only forwarder of the production `current_boss_pid` operation. Shipped binaries must
    /// not call this.
    pub fn current_boss_pid(&self) -> Option<libc::pid_t> {
        self.inner.current_boss_pid()
    }

    /// Fixture-only forwarder of the production `set_app_pid` operation. Shipped binaries must not
    /// call this.
    pub fn set_app_pid(&self, pid: libc::pid_t) {
        self.inner.set_app_pid(pid);
    }

    /// Fixture-only forwarder of the production `current_app_pid` operation. Shipped binaries must
    /// not call this.
    pub fn current_app_pid(&self) -> Option<libc::pid_t> {
        self.inner.current_app_pid()
    }

    /// Install a stubbed `Tmux` used by husk sweep and worker reap instead of resolving a real tmux
    /// binary. When unset, those paths fall back to `resolve_tmux()` / the engine socket.
    pub fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux) {
        self.inner.set_tmux_override_for_test(tmux);
    }

    /// Fixture-only forwarder of the production `release_worker_pane` operation. Shipped binaries
    /// must not call this.
    pub async fn release_worker_pane(&self, run_id: &str) -> boss_engine_completion::PaneReleaseOutcome {
        self.inner.release_worker_pane(run_id).await
    }

    /// Fixture-only forwarder of the production `watch_approval_prompt` operation. Shipped binaries
    /// must not call this.
    pub fn watch_approval_prompt(&self, incoming: &boss_engine_runtime::events_socket::IncomingHookEvent) {
        self.inner.watch_approval_prompt(incoming);
    }

    /// Fixture-only forwarder of the production `has_approval_watch` operation. Shipped binaries
    /// must not call this.
    pub fn has_approval_watch(&self, run_id: &str) -> bool {
        self.inner.has_approval_watch(run_id)
    }

    /// Fixture-only forwarder of the production `forget_approval_watch` operation. Shipped binaries
    /// must not call this.
    pub fn forget_approval_watch(&self, run_id: &str) {
        self.inner.forget_approval_watch(run_id);
    }

    /// Fixture-only forwarder of the production `queue_probe` operation. Shipped binaries must not
    /// call this.
    pub fn queue_probe(&self, run_id: String, text: String, urgent: bool) -> String {
        self.inner.queue_probe(run_id, text, urgent)
    }

    /// Fixture-only forwarder of the production `publish_driver_availability_if_changed` operation.
    /// Shipped binaries must not call this.
    pub async fn publish_driver_availability_if_changed(&self) {
        self.inner.publish_driver_availability_if_changed().await;
    }

    /// Fixture-only forwarder of the production `quota_health_issues` operation. Shipped binaries
    /// must not call this.
    pub fn quota_health_issues(&self) -> Vec<boss_protocol::EngineHealthIssue> {
        self.inner.quota_health_issues()
    }

    /// Fixture-only forwarder of the production `hosted_pane_slot_for_run` operation. Shipped
    /// binaries must not call this.
    pub fn hosted_pane_slot_for_run(&self, run_id: &str) -> Option<u8> {
        self.inner.hosted_pane_slot_for_run(run_id)
    }

    /// Fixture-only forwarder of the production `in_flight_probe_id` operation. Shipped binaries
    /// must not call this.
    pub fn in_flight_probe_id(&self, run_id: &str) -> Option<String> {
        self.inner.in_flight_probe_id(run_id)
    }

    /// Fixture-only forwarder of the production `has_in_flight_probe` operation. Shipped binaries
    /// must not call this.
    pub fn has_in_flight_probe(&self, run_id: &str) -> bool {
        self.inner.has_in_flight_probe(run_id)
    }

    /// Fixture-only forwarder of the production `clear_boss_pid` operation. Shipped binaries must
    /// not call this.
    pub fn clear_boss_pid(&self) {
        self.inner.clear_boss_pid();
    }

    /// Fixture-only forwarder of the production `selected_product_state` operation. Shipped
    /// binaries must not call this.
    pub async fn selected_product_state(&self) -> boss_protocol::SelectedProductState {
        self.inner.selected_product_state().await
    }

    /// Fixture-only forwarder of the production `store_post_bind_startup` operation. Shipped
    /// binaries must not call this.
    pub fn store_post_bind_startup(&self, ledger: boss_protocol::StartupTimingLedger) {
        self.inner.store_post_bind_startup(ledger);
    }

    /// Fixture-only forwarder of the production `restore_spoke_turns` operation. Shipped binaries
    /// must not call this.
    pub fn restore_spoke_turns(&self) -> Result<(), String> {
        self.inner.restore_spoke_turns()
    }

    /// Clear in-memory spoke turn state via `SpokeTurns::clear_spoke_turns_for_test`. Shipped
    /// binaries must not call this.
    pub fn clear_spoke_turns(&self) {
        self.inner.spoke_turns.clear_spoke_turns_for_test();
    }

    /// Fixture-only forwarder of the production `list_hosted_pane_statuses` operation. Shipped
    /// binaries must not call this.
    pub async fn list_hosted_pane_statuses(&self) -> Result<Vec<boss_protocol::HostedPaneStatus>, RetirePaneError> {
        self.inner.list_hosted_pane_statuses().await
    }

    /// Fixture-only forwarder of the production `probe_lifecycle_state` operation. Shipped binaries
    /// must not call this.
    pub fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState> {
        self.inner.probe_lifecycle_state(probe_id)
    }

    /// Construct a `SpokeSlotResolver` via `SpokeSlotResolver::new_spoke_slot_resolver_for_test`.
    /// Shipped binaries must not call this.
    pub fn spoke_slot_resolver(&self) -> super::spoke_projection::SpokeSlotResolver {
        super::spoke_projection::SpokeSlotResolver::new_spoke_slot_resolver_for_test(self.inner.clone())
    }

    /// Fixture-only forwarder of the production `spoke_parked_for_delivery` operation. Shipped
    /// binaries must not call this.
    pub fn spoke_parked_for_delivery(&self, run: &str) -> bool {
        super::spoke_probes::spoke_parked_for_delivery(&self.inner, run)
    }

    /// Fixture-only forwarder of the production `approval_prompt_to_watch` operation. Shipped
    /// binaries must not call this.
    pub fn approval_prompt_to_watch(
        &self,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> Option<(String, super::approval_prompt::OutstandingApprovalPrompt)> {
        self.inner.approval_prompt_to_watch(incoming)
    }

    /// Fixture-only forwarder of the production `fail_if_approval_prompt_unanswered` operation.
    /// Shipped binaries must not call this.
    pub async fn fail_if_approval_prompt_unanswered(
        &self,
        run_id: &str,
        mark: &super::approval_prompt::OutstandingApprovalPrompt,
        waited: Duration,
        progress: &mut super::approval_prompt::UnansweredPromptProgress,
    ) -> super::approval_prompt::UnansweredPromptOutcome {
        self.inner
            .fail_if_approval_prompt_unanswered(run_id, mark, waited, progress)
            .await
    }

    /// Fixture-only forwarder of the production `hosted_pane_run_for_slot` operation. Shipped
    /// binaries must not call this.
    pub async fn hosted_pane_run_for_slot(&self, slot_id: u8) -> super::pane_ops::SlotOccupancy {
        self.inner.hosted_pane_run_for_slot(slot_id).await
    }

    /// Fixture-only forwarder of the production `queue_task_update_probe` operation. Shipped
    /// binaries must not call this.
    pub fn queue_task_update_probe(
        &self,
        run_id: &str,
        edit: super::task_update_notice::TaskEdit,
        edit_is_newer: bool,
    ) -> Option<super::probes::TaskUpdateQueued> {
        self.inner.queue_task_update_probe(run_id, edit, edit_is_newer)
    }

    /// Fixture-only forwarder of the production `try_reserve_probe_for_delivery` operation. Shipped
    /// binaries must not call this.
    pub fn try_reserve_probe_for_delivery(
        &self,
        run_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<super::probes::PendingProbe> {
        self.inner
            .try_reserve_probe_for_delivery(run_id, transcript_path, offset_bytes)
    }

    /// Fixture-only forwarder of the production `try_reserve_specific_probe_for_delivery`
    /// operation. Shipped binaries must not call this.
    pub fn try_reserve_specific_probe_for_delivery(
        &self,
        run_id: &str,
        probe_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<super::probes::PendingProbe> {
        self.inner
            .try_reserve_specific_probe_for_delivery(run_id, probe_id, transcript_path, offset_bytes)
    }

    /// Fixture-only forwarder of the production `queue_engine_probe` operation. Shipped binaries
    /// must not call this.
    pub fn queue_engine_probe(&self, run_id: String, text: String, origin: super::probes::ProbeOrigin) -> String {
        self.inner.queue_engine_probe(run_id, text, origin)
    }

    /// Fixture-only forwarder of the production `set_probe_lifecycle` operation. Shipped binaries
    /// must not call this.
    pub fn set_probe_lifecycle(&self, probe_id: &str, state: boss_protocol::ProbeDeliveryState) {
        self.inner.set_probe_lifecycle(probe_id, state);
    }

    /// Fixture-only forwarder of the production `set_probe_submission` operation. Shipped binaries
    /// must not call this.
    pub fn set_probe_submission(
        &self,
        probe_id: &str,
        submitted: bool,
        resumed: Option<boss_protocol::ProbeResumeEvidence>,
    ) {
        self.inner.set_probe_submission(probe_id, submitted, resumed);
    }

    /// Fixture-only forwarder of the production `bind_probe_queuer` operation. Shipped binaries
    /// must not call this.
    pub fn bind_probe_queuer(&self, queuer: &super::probes::ServerStateProbeQueuer) {
        queuer.set_server_state(Arc::downgrade(&self.inner));
    }

    /// Fixture-only forwarder of the production `bind_pane_releaser` operation. Shipped binaries
    /// must not call this.
    pub fn bind_pane_releaser(&self, releaser: &ServerStatePaneReleaser) {
        releaser.set_server_state(Arc::downgrade(&self.inner));
    }

    /// Fixture-only forwarder of the production `queue_task_update_notice` operation. Shipped
    /// binaries must not call this.
    pub fn queue_task_update_notice(&self, run_id: &str, edit: super::task_update_notice::TaskEdit) -> Option<String> {
        self.inner.queue_task_update_notice(run_id, edit)
    }

    /// Fixture-only forwarder of the production `deliver_task_update_notice` operation. Shipped
    /// binaries must not call this.
    pub async fn deliver_task_update_notice(&self, run_id: &str, probe_id: &str) {
        self.inner.deliver_task_update_notice(run_id, probe_id).await
    }

    /// Fixture-only forwarder of the production `release_probe_reservation` operation. Shipped
    /// binaries must not call this.
    pub fn release_probe_reservation(
        &self,
        run_id: &str,
        probe: super::probes::PendingProbe,
    ) -> super::probes::ReleasedReservation {
        self.inner.release_probe_reservation(run_id, probe)
    }

    /// Pop the next pending probe without claiming the in-flight slot. Fixture-only; production
    /// delivery uses `try_reserve_probe_for_delivery`. Enforced by the `fixture_control` marker.
    pub fn pop_pending_probe(&self, run_id: &str) -> Option<super::probes::PendingProbe> {
        self.inner.pop_pending_probe(run_id)
    }

    /// Fixture-only forwarder of the production `send_input_to_worker` operation. Shipped binaries
    /// must not call this.
    pub async fn send_input_to_worker(
        &self,
        run_id: &str,
        text: String,
    ) -> Result<u8, super::pane_ops::SendInputError> {
        self.inner.send_input_to_worker(run_id, text).await
    }

    /// Fixture-only forwarder of the production `interrupt_worker_pane` operation. Shipped binaries
    /// must not call this.
    pub async fn interrupt_worker_pane(&self, run_id: &str) -> Result<u8, super::pane_ops::InterruptPaneError> {
        self.inner.interrupt_worker_pane(run_id).await
    }

    /// Fixture-only forwarder of the production `resubmit_prompt` operation. Shipped binaries must
    /// not call this.
    pub async fn resubmit_prompt(&self, execution_id: &str) -> anyhow::Result<()> {
        boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper::resubmit_prompt(self.inner.as_ref(), execution_id).await
    }

    /// Fixture-only forwarder of the production `queue_probe_resolving_worker_signal` operation.
    /// Shipped binaries must not call this.
    pub fn queue_probe_resolving_worker_signal(
        &self,
        run_id: String,
        text: String,
        urgent: bool,
        interrupt: bool,
    ) -> String {
        self.inner
            .queue_probe_resolving_worker_signal(run_id, text, urgent, interrupt)
    }

    /// Fixture-only forwarder of the production `send_pane_text_checked` operation. Shipped
    /// binaries must not call this.
    pub async fn send_pane_text_checked(
        &self,
        run_id: &str,
        slot_id: u8,
        text: &str,
    ) -> Result<(), super::pane_delivery::PaneSendFailure> {
        self.inner.send_pane_text_checked(run_id, slot_id, text).await
    }

    /// Fixture-only forwarder of the production `start_live_status_slot` operation. Shipped
    /// binaries must not call this.
    pub fn start_live_status_slot(&self, slot_id: u8, run_id: &str, driver: Arc<dyn AgentDriver>) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::start_live_status_slot(
            self.inner.as_ref(),
            slot_id,
            run_id,
            driver,
        );
    }

    /// Fixture-only forwarder of the production `timer_wheel` operation. Shipped binaries must not
    /// call this.
    pub fn timer_wheel(&self) -> &std::sync::OnceLock<Arc<boss_timer_wheel::TimerWheel>> {
        &self.inner.timer_wheel
    }

    /// Fixture-only forwarder of the production `spawn_driver_availability_broadcaster` operation.
    /// Shipped binaries must not call this.
    pub fn spawn_driver_availability_broadcaster(&self) -> tokio::task::JoinHandle<()> {
        self.inner.spawn_driver_availability_broadcaster()
    }

    /// Fixture-only forwarder of the production `broadcast_live_worker_states` operation. Shipped
    /// binaries must not call this.
    pub async fn broadcast_live_worker_states(&self) {
        self.inner.broadcast_live_worker_states().await;
    }

    /// Fixture-only forwarder of the production `set_hub_stream` operation. Shipped binaries must
    /// not call this.
    pub fn set_hub_stream(&self, stream: Option<boss_engine_runtime::hub::HubStream>) {
        self.inner.set_hub_stream(stream);
    }

    /// Fixture-only forwarder of the production `shutdown_workers` operation. Shipped binaries must
    /// not call this.
    pub async fn shutdown_workers(&self) {
        self.inner.shutdown_workers().await;
    }
}

#[async_trait::async_trait]
/// Production [`TranscriptPathResolver`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::live_status_loop::TranscriptPathResolver for TestServer {
    async fn transcript_path(&self, run_id: &str) -> Option<std::path::PathBuf> {
        boss_engine_runtime::live_status_loop::TranscriptPathResolver::transcript_path(self.inner.as_ref(), run_id)
            .await
    }

    async fn transcript_read_limit(&self, path: &std::path::Path) -> Result<u64, String> {
        boss_engine_runtime::live_status_loop::TranscriptPathResolver::transcript_read_limit(self.inner.as_ref(), path)
            .await
    }

    async fn worker_can_refresh(
        &self,
        run_id: &str,
    ) -> boss_engine_runtime::worker_refresh_liveness::WorkerRefreshPermit {
        boss_engine_runtime::live_status_loop::TranscriptPathResolver::worker_can_refresh(self.inner.as_ref(), run_id)
            .await
    }

    async fn transcript_containment_root(&self, run_id: &str) -> Option<std::path::PathBuf> {
        boss_engine_runtime::live_status_loop::TranscriptPathResolver::transcript_containment_root(
            self.inner.as_ref(),
            run_id,
        )
        .await
    }
}

#[async_trait::async_trait]
/// Production [`WorkerReaper`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::terminal_work_sweep::WorkerReaper for TestServer {
    async fn reap_terminal_worker(&self, run_id: &str) {
        let _ = self.inner.release_worker_pane(run_id).await;
    }
}

#[async_trait::async_trait]
/// Production [`StaleWorkerReaper`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper for TestServer {
    fn record_worker_stop(&self) -> bool {
        boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper::record_worker_stop(&*self.inner)
    }

    async fn reap_worker(&self, execution_id: &str) {
        boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper::reap_worker(self.inner.as_ref(), execution_id)
            .await;
    }

    async fn reap_worker_with_outcome(
        &self,
        execution_id: &str,
    ) -> boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome {
        boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper::reap_worker_with_outcome(
            self.inner.as_ref(),
            execution_id,
        )
        .await
    }
}

#[cfg(test)]
pub fn test_server_state() -> (TestServer, tempfile::TempDir) {
    TestServer::new()
}

#[cfg(test)]
pub fn test_server_state_with_fakes() -> (TestServer, tempfile::TempDir) {
    TestServer::with_fakes()
}

#[cfg(test)]
pub fn test_server_state_with_overrides(overrides: ServerStateOverrides) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(overrides)
}

#[cfg(test)]
pub fn test_server_state_with_credentials(
    overrides: ServerStateOverrides,
    credentials: Credentials,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_credentials(overrides, credentials)
}

#[cfg(test)]
pub fn test_server_state_with_flag_registries(
    flags: Vec<boss_feature_flags::FeatureFlagSpec>,
    experiments: Vec<boss_feature_flags::ExperimentSpec>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(ServerStateOverrides {
        feature_flag_registries: Some((flags, experiments)),
        ..Default::default()
    })
}

#[cfg(test)]
pub(crate) fn source_collector_overrides(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> ServerStateOverrides {
    service_adapters::with_source_collector(collector, branch_verifier)
}

#[cfg(test)]
pub fn test_server_state_with_source_collector(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(source_collector_overrides(collector, branch_verifier))
}

#[cfg(test)]
pub(crate) fn fakes_pr_detector_overrides(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
) -> ServerStateOverrides {
    service_adapters::with_pr_detector(pr_detector, workspace_diff_verifier, branch_verifier)
}

#[cfg(test)]
pub fn test_server_state_with_fakes_and_pr_detector(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
) -> (TestServer, tempfile::TempDir) {
    test_server_state_with_fakes_pr_detector_and_verifier(pr_detector, workspace_diff_verifier, None)
}

#[cfg(test)]
pub fn test_server_state_with_fakes_pr_detector_and_verifier(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(fakes_pr_detector_overrides(
        pr_detector,
        workspace_diff_verifier,
        branch_verifier,
    ))
}

#[cfg(test)]
pub use boss_engine_app_test_support::session_fixtures::*;
#[cfg(test)]
pub use session_adapter::make_session_sink;

/// Fixture-only forwarder of the production `handle_frontend_connection` operation. Shipped
/// binaries must not call this.
pub async fn handle_frontend_connection(
    stream: UnixStream,
    server: TestServer,
    peer_pid: Option<libc::pid_t>,
) -> Result<()> {
    super::frontend_connection::handle_frontend_connection(stream, server.inner, peer_pid).await
}

/// Fixture-only forwarder of the production `serve_frontend_connection` operation. Shipped binaries
/// must not call this.
pub async fn serve_frontend_connection(
    stream: UnixStream,
    server: TestServer,
    peer_pid: Option<libc::pid_t>,
    peer_process: Option<String>,
) -> (SessionEndReason, Result<()>) {
    super::frontend_connection::serve_frontend_connection(stream, server.inner, peer_pid, peer_process).await
}

/// Fixture-only forwarder of the production `dispatch_request` operation. Shipped binaries must not
/// call this.
pub async fn dispatch_request(ctx: Dispatch, request: FrontendRequest, bulk_read: bool) {
    super::dispatch::dispatch_request(ctx, request, bulk_read).await
}

/// Fixture-only re-export of production `dispatch` operations.
pub mod dispatch {
    #[doc(inline)]
    pub use super::dispatch_request;
}

/// Fixture-only forwarder of the production `publish_work_invalidation` operation. Shipped binaries
/// must not call this.
pub async fn publish_work_invalidation(
    server: &TestServer,
    origin_session_id: &str,
    origin_request_id: &str,
    topics: Vec<String>,
    reason: &str,
    product_id: Option<String>,
    item_ids: Vec<String>,
) -> u64 {
    super::handler_helpers::publish_work_invalidation(
        &server.inner,
        origin_session_id,
        origin_request_id,
        topics,
        reason,
        product_id,
        item_ids,
    )
    .await
}

/// Fixture-only forwarder of the production `publish_runtime_work_invalidation` operation. Shipped
/// binaries must not call this.
pub async fn publish_runtime_work_invalidation(
    server: &TestServer,
    origin_session_id: &str,
    origin_request_id: &str,
    topics: Vec<String>,
    reason: &str,
    product_id: Option<String>,
    item_ids: Vec<String>,
) -> u64 {
    super::handler_helpers::publish_runtime_work_invalidation(
        &server.inner,
        origin_session_id,
        origin_request_id,
        topics,
        reason,
        product_id,
        item_ids,
    )
    .await
}

/// Fixture-only forwarder of the production `build_engine_health_report` operation. Shipped
/// binaries must not call this.
pub fn build_engine_health_report(server: &TestServer) -> boss_protocol::EngineHealthReport {
    super::handler_helpers::build_engine_health_report(&server.inner)
}

/// Fixture-only re-export of production `read_admission` operations.
pub mod read_admission {
    /// Fixture-only forwarder of the production `key` operation. Shipped binaries must not call
    /// this.
    pub fn key(request: &boss_protocol::FrontendRequest) -> String {
        crate::app::read_admission::key(request)
    }

    /// Fixture-only forwarder of the production `read_lane` operation. Shipped binaries must not
    /// call this.
    pub fn read_lane(request: &boss_protocol::FrontendRequest) -> ReadLane {
        crate::app::read_admission::read_lane(request)
    }

    #[doc(inline)]
    pub use boss_protocol::AdmissionLane as ReadLane;
}

#[doc(inline)]
pub use handlers::worker_events::{
    dispatch_live_worker_state, dispatch_probe_on_stop, dispatch_probe_reply_on_stop, dispatch_worker_event_fanout,
};

/// Exercise the production router with the same dispatch identity as socket ingress.
pub async fn handle_request(ctx: Dispatch, request: FrontendRequest) {
    dispatch_request(ctx, request, false).await;
}

#[doc(inline)]
pub use super::{PeerClass, ServeDependencies, ServeOverrides, serve_with_overrides};

#[cfg(test)]
pub mod background_confinement {
    #[doc(inline)]
    pub use super::socket_peer::forbidden;
    use super::*;
    /// Fixture-only forwarder of the production `child_requests` operation. Shipped binaries must
    /// not call this.
    pub async fn child_requests(server: Arc<TestServer>, requests: &[serde_json::Value]) -> Vec<serde_json::Value> {
        socket_peer::child_requests(server.inner.clone(), requests).await
    }
    /// Fixture-only forwarder of the production `snapshot` operation. Shipped binaries must not
    /// call this.
    pub fn snapshot(server: &TestServer) -> Vec<String> {
        socket_peer::snapshot(&server.inner)
    }
}
