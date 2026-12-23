//! Narrow test-server API for independent app suites.
//!
//! [`TestServer`] wraps private [`super::ServerState`] and exposes clones of
//! shared `Arc` service handles under matching field names. Public signatures
//! never mention `ServerState`. Compiled under `cfg(any(test, feature = "test-support"))`
//! for the app fixture rlib and remaining in-crate `app_test`.
//!
//! Visibility convention for exposing items from private `crate::app::*` modules:
//! - Functions stay `pub(super)` in their production module and are exposed
//!   through thin forwarding wrappers (`wrap_rpc!` or `pub [async] fn`) in
//!   `test_api/handlers.rs`.
//! - Types, traits, and constants that cannot be wrapped are declared `pub`
//!   inside their private module (unreachable outside `test_api`) and
//!   re-exported with `pub use` from `test_api`.

mod conversation;
pub use conversation::*;
mod board_dispatch;
mod probe;
mod worker;
pub mod worker_prelude;
pub mod worker_routes;
mod worker_state;
mod worker_traits;
pub use board_dispatch::*;
pub(crate) mod fixtures;
mod handlers;
pub mod proposal_fixtures;
pub mod proposal_prelude;
pub mod proposal_probes;
pub mod proposal_server;
pub(in crate::app) mod socket_peer;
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
pub use boss_engine_runtime::worker_registry::WorkerRegistry;
use boss_event_bus::EventBus;
use boss_execution_contracts::ExecutionPublisher;
use boss_observation_contracts::ci_observations::CiObservations;
use boss_protocol::{
    EngineToAppRequest, EngineToAppResponse, FrontendEvent, FrontendEventEnvelope, FrontendRequest, TopicEventPayload,
};
use boss_rpc_session_queue::session_queue::{SessionSink, TopicBroker};
use boss_work_db::WorkDb;
use tokio::net::UnixStream;
use tokio::sync::oneshot;

use super::ServerState;

pub use super::app_session::{APP_CHANNEL_UNHEALTHY_STREAK, AppSessionHandle};
pub use super::broker_publisher::BrokerExecutionPublisher;
pub use super::coordinator_chat::{CoordinatorChatSlot, CoordinatorRegistry};
pub use super::pane_ops::RetirePaneError;
pub use super::process_signals::{current_parent_pid, pid_is_alive};
pub use super::tmux_teardown::ServerStatePaneReleaser;
pub use super::{
    AppChannelHealth, AppChannelHealthSnapshot, Credentials, Dispatch, SendToAppError, ServerStateOverrides,
};
pub use crate::app::coordinator_handoff::PendingAuthorizationDelivery;
pub use crate::metrics_init;
pub use boss_engine_completion::PaneReleaseOutcome;
pub use boss_engine_driver::AgentDriver;
pub use boss_engine_runtime::config::RuntimeConfig;
pub use boss_engine_runtime::events_socket::peer_pid;
pub use boss_engine_runtime::external_tracker::github_oauth::{GitHubAuthState, KeychainTokenStore};
pub use boss_engine_runtime::live_status_loop::TranscriptPathResolver;
pub use boss_engine_utils::token::constant_time_eq;
pub use boss_engine_worker_policy::RpcTier;
pub use boss_protocol::{
    ExecutionKind, ExecutionStatus, ProbeDeliveryState, ProbeResumeEvidence, ProposalKind, ProposalState,
    ReviewBatchPhase, TOPIC_WORKER_LIVE_STATES, WorkerProposal, work_product_topic,
};
pub use boss_rpc_handler_context::send_response;
pub use boss_rpc_session_queue::frontend_metrics;
pub use boss_rpc_session_queue::session_end;
pub use boss_rpc_session_queue::session_end::{SessionEndReason, read_error_is_peer_disconnect};
pub use boss_rpc_work_catalog::{ideas, products, projects};
pub use boss_work_db::{TaskStatus, WorkItem};
pub use serde_json::{Value, json};

pub use fixtures::*;
pub use handlers::handler_helpers::{
    METADATA_KEY_AUTOMATION_PAUSE_REASON, METADATA_KEY_AUTOMATION_PAUSED, METADATA_KEY_AUTOMATION_PAUSED_SINCE,
    METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT, METADATA_KEY_DISPATCH_PAUSE_ORIGIN, METADATA_KEY_DISPATCH_PAUSE_REASON,
    METADATA_KEY_DISPATCH_PAUSED, METADATA_KEY_DISPATCH_PAUSED_SINCE, TranscriptResolution, active_chore_run_id,
    active_to_todo_execution, build_chore_update_message, build_live_status_debug_report, duplicate_or_work_error,
    in_review_chore_execution, live_execution_for_task_id, load_automation_paused_state,
    load_dispatch_concurrency_limit, load_live_status_disabled_slots, persist_live_status_disabled_slots,
    resolve_transcript_for_tail, segment_to_wire, tail_lines_from_content,
};
pub use handlers::pane_ops::SlotOccupancy;
pub use handlers::probes::ProbeDispatchOutcome;
pub use handlers::process_signals::{register_app_session_trust_ok, resolve_status_actor};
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
pub struct TestCoordinator {
    pub tmux_lock: Arc<tokio::sync::Mutex<()>>,
    pub history_import_lock: Arc<tokio::sync::Mutex<()>>,
    pub handoff_written: Arc<tokio::sync::Notify>,
    pub attached_spawn_token: Arc<std::sync::Mutex<Option<String>>>,
    pub reset_in_flight: Arc<std::sync::atomic::AtomicBool>,
    pub chat: Arc<std::sync::Mutex<CoordinatorRegistry>>,
    pub authorization_delivery_pending:
        Arc<std::sync::Mutex<Option<crate::app::coordinator_handoff::PendingAuthorizationDelivery>>>,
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

/// Every app unit test owns fresh storage; no native backend is in this crate.
#[derive(Default)]
pub struct MemoryCredentialStore(std::sync::Mutex<Option<String>>);

impl boss_credential_store::CredentialStore for MemoryCredentialStore {
    fn get_raw(&self) -> Result<Option<String>, boss_credential_store::CredentialStoreError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn set_raw(&self, value: &str) -> Result<(), boss_credential_store::CredentialStoreError> {
        *self.0.lock().unwrap() = Some(value.to_owned());
        Ok(())
    }
    fn delete_raw(&self) -> Result<(), boss_credential_store::CredentialStoreError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

pub fn test_credentials() -> Credentials {
    Credentials {
        github: Arc::new(MemoryCredentialStore::default()),
        trunk: Arc::new(MemoryCredentialStore::default()),
    }
}

/// Shared constructor used by [`TestServer`] and remaining in-crate helpers.
pub(in crate::app) fn build_server_state(
    mut overrides: ServerStateOverrides,
    credentials: Credentials,
) -> (Arc<ServerState>, tempfile::TempDir) {
    overrides
        .run_cost_capture
        .get_or_insert_with(|| Arc::new(boss_engine_runtime::run_cost::RunCostCapture::new()));
    // Copy the storage fixture's immutable, fully migrated schema instead of
    // replaying every migration for every server (480 times in the question
    // matrix alone). Each fixture still owns its own on-disk WAL database.
    // An injected `work_db` is kept so a restart can rebuild ServerState over
    // the same file.
    let temp = if overrides.work_db.is_none() {
        let (temp, db) = boss_work_db::test_support::open_db();
        overrides.work_db = Some(db);
        temp
    } else {
        tempfile::tempdir().unwrap()
    };
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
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

fn wrap(state: Arc<ServerState>, temp: tempfile::TempDir) -> (TestServer, tempfile::TempDir) {
    (wrap_state(state), temp)
}

impl TestServer {
    pub fn new() -> (Self, tempfile::TempDir) {
        Self::with_overrides(ServerStateOverrides::default())
    }

    pub fn with_overrides(overrides: ServerStateOverrides) -> (Self, tempfile::TempDir) {
        let (state, temp) = build_server_state(overrides, test_credentials());
        wrap(state, temp)
    }

    pub fn with_credentials(overrides: ServerStateOverrides, credentials: Credentials) -> (Self, tempfile::TempDir) {
        let (state, temp) = build_server_state(overrides, credentials);
        wrap(state, temp)
    }

    pub fn with_fakes() -> (Self, tempfile::TempDir) {
        Self::with_overrides(ServerStateOverrides {
            cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
            execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
            ..Default::default()
        })
    }

    /// Build over an already-configured [`RuntimeConfig`]. The caller keeps
    /// the `TempDir` that owns `cfg`'s database path.
    pub fn from_config(cfg: Arc<RuntimeConfig>, overrides: ServerStateOverrides) -> Self {
        Self::from_config_with_pids(cfg, None, overrides)
    }

    pub fn from_config_with_pids(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        overrides: ServerStateOverrides,
    ) -> Self {
        let state = ServerState::new_arc_with_credentials(cfg, app_pid, None, overrides, test_credentials()).unwrap();
        wrap_state(state)
    }

    pub async fn send_to_app(
        &self,
        request: EngineToAppRequest,
        wait: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        self.inner.send_to_app(request, wait).await
    }

    pub async fn register_app_session(&self, session_id: String, sink: Arc<SessionSink>) {
        self.inner.register_app_session(session_id, sink).await
    }

    pub async fn deliver_app_response(&self, session_id: &str, request_id: &str, response: EngineToAppResponse) {
        self.inner.deliver_app_response(session_id, request_id, response).await
    }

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

    pub fn broker_publisher(&self) -> BrokerExecutionPublisher {
        BrokerExecutionPublisher::builder()
            .work_db(self.work_db.clone())
            .event_bus(self.event_bus.clone())
            .topic_broker(self.topic_broker.clone())
            .work_revision(self.work_revision.clone())
            .metrics(self.metrics.clone())
            .build()
    }

    pub fn authorize_rpc(&self, tier: RpcTier, peer_pid: Option<libc::pid_t>) -> bool {
        self.inner.authorize_rpc(tier, peer_pid)
    }

    pub async fn retire_pane(&self, slot_id: u8) -> Result<(), RetirePaneError> {
        self.inner.retire_pane(slot_id).await
    }

    pub fn pending_probe_count(&self, run_id: &str) -> usize {
        self.inner.pending_probe_count(run_id)
    }

    pub fn set_boss_pid(&self, pid: libc::pid_t) {
        self.inner.set_boss_pid(pid);
    }

    pub fn current_boss_pid(&self) -> Option<libc::pid_t> {
        self.inner.current_boss_pid()
    }

    pub fn set_app_pid(&self, pid: libc::pid_t) {
        self.inner.set_app_pid(pid);
    }

    pub fn current_app_pid(&self) -> Option<libc::pid_t> {
        self.inner.current_app_pid()
    }

    pub fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux) {
        self.inner.set_tmux_override_for_test(tmux);
    }

    pub async fn release_worker_pane(&self, run_id: &str) -> boss_engine_completion::PaneReleaseOutcome {
        self.inner.release_worker_pane(run_id).await
    }

    pub fn watch_approval_prompt(&self, incoming: &boss_engine_runtime::events_socket::IncomingHookEvent) {
        self.inner.watch_approval_prompt(incoming);
    }

    pub fn has_approval_watch(&self, run_id: &str) -> bool {
        self.inner.has_approval_watch(run_id)
    }

    pub fn forget_approval_watch(&self, run_id: &str) {
        self.inner.forget_approval_watch(run_id);
    }

    pub fn queue_probe(&self, run_id: String, text: String, urgent: bool) -> String {
        self.inner.queue_probe(run_id, text, urgent)
    }

    pub async fn publish_driver_availability_if_changed(&self) {
        self.inner.publish_driver_availability_if_changed().await;
    }

    pub fn quota_health_issues(&self) -> Vec<boss_protocol::EngineHealthIssue> {
        self.inner.quota_health_issues()
    }

    pub fn hosted_pane_slot_for_run(&self, run_id: &str) -> Option<u8> {
        self.inner.hosted_pane_slot_for_run(run_id)
    }

    pub fn in_flight_probe_id(&self, run_id: &str) -> Option<String> {
        self.inner.in_flight_probe_id(run_id)
    }

    pub fn has_in_flight_probe(&self, run_id: &str) -> bool {
        self.inner.has_in_flight_probe(run_id)
    }

    pub fn clear_boss_pid(&self) {
        self.inner.clear_boss_pid();
    }

    pub async fn selected_product_state(&self) -> boss_protocol::SelectedProductState {
        self.inner.selected_product_state().await
    }

    pub fn store_post_bind_startup(&self, ledger: boss_protocol::StartupTimingLedger) {
        self.inner.store_post_bind_startup(ledger);
    }

    pub fn restore_spoke_turns(&self) -> Result<(), String> {
        self.inner.restore_spoke_turns()
    }

    pub fn clear_spoke_turns(&self) {
        self.inner.spoke_turns.clear();
    }

    pub async fn list_hosted_pane_statuses(&self) -> Result<Vec<boss_protocol::HostedPaneStatus>, RetirePaneError> {
        self.inner.list_hosted_pane_statuses().await
    }

    pub fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState> {
        self.inner.probe_lifecycle_state(probe_id)
    }

    pub fn spoke_slot_resolver(&self) -> super::spoke_projection::SpokeSlotResolver {
        super::spoke_projection::SpokeSlotResolver::new(self.inner.clone())
    }

    pub fn spoke_parked_for_delivery(&self, run: &str) -> bool {
        super::spoke_probes::spoke_parked_for_delivery(&self.inner, run)
    }

    pub fn approval_prompt_to_watch(
        &self,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> Option<(String, super::approval_prompt::OutstandingApprovalPrompt)> {
        self.inner.approval_prompt_to_watch(incoming)
    }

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

    pub async fn hosted_pane_run_for_slot(&self, slot_id: u8) -> super::pane_ops::SlotOccupancy {
        self.inner.hosted_pane_run_for_slot(slot_id).await
    }

    pub fn queue_task_update_probe(
        &self,
        run_id: &str,
        edit: super::task_update_notice::TaskEdit,
        edit_is_newer: bool,
    ) -> Option<super::probes::TaskUpdateQueued> {
        self.inner.queue_task_update_probe(run_id, edit, edit_is_newer)
    }

    pub fn try_reserve_probe_for_delivery(
        &self,
        run_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<super::probes::PendingProbe> {
        self.inner
            .try_reserve_probe_for_delivery(run_id, transcript_path, offset_bytes)
    }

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

    pub fn queue_engine_probe(&self, run_id: String, text: String, origin: super::probes::ProbeOrigin) -> String {
        self.inner.queue_engine_probe(run_id, text, origin)
    }

    pub fn set_probe_lifecycle(&self, probe_id: &str, state: boss_protocol::ProbeDeliveryState) {
        self.inner.set_probe_lifecycle(probe_id, state);
    }

    pub fn set_probe_submission(
        &self,
        probe_id: &str,
        submitted: bool,
        resumed: Option<boss_protocol::ProbeResumeEvidence>,
    ) {
        self.inner.set_probe_submission(probe_id, submitted, resumed);
    }

    pub fn bind_probe_queuer(&self, queuer: &super::probes::ServerStateProbeQueuer) {
        queuer.set_server_state(Arc::downgrade(&self.inner));
    }

    pub fn bind_pane_releaser(&self, releaser: &ServerStatePaneReleaser) {
        releaser.set_server_state(Arc::downgrade(&self.inner));
    }

    pub fn queue_task_update_notice(&self, run_id: &str, edit: super::task_update_notice::TaskEdit) -> Option<String> {
        self.inner.queue_task_update_notice(run_id, edit)
    }

    pub async fn deliver_task_update_notice(&self, run_id: &str, probe_id: &str) {
        self.inner.deliver_task_update_notice(run_id, probe_id).await
    }

    pub fn release_probe_reservation(
        &self,
        run_id: &str,
        probe: super::probes::PendingProbe,
    ) -> super::probes::ReleasedReservation {
        self.inner.release_probe_reservation(run_id, probe)
    }

    pub fn pop_pending_probe(&self, run_id: &str) -> Option<super::probes::PendingProbe> {
        self.inner.pop_pending_probe(run_id)
    }

    pub async fn send_input_to_worker(
        &self,
        run_id: &str,
        text: String,
    ) -> Result<u8, super::pane_ops::SendInputError> {
        self.inner.send_input_to_worker(run_id, text).await
    }

    pub async fn interrupt_worker_pane(&self, run_id: &str) -> Result<u8, super::pane_ops::InterruptPaneError> {
        self.inner.interrupt_worker_pane(run_id).await
    }

    pub async fn resubmit_prompt(&self, execution_id: &str) -> anyhow::Result<()> {
        boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper::resubmit_prompt(self.inner.as_ref(), execution_id).await
    }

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

    pub async fn send_pane_text_checked(
        &self,
        run_id: &str,
        slot_id: u8,
        text: &str,
    ) -> Result<(), super::pane_delivery::PaneSendFailure> {
        self.inner.send_pane_text_checked(run_id, slot_id, text).await
    }

    pub fn start_live_status_slot(&self, slot_id: u8, run_id: &str, driver: Arc<dyn AgentDriver>) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::start_live_status_slot(
            self.inner.as_ref(),
            slot_id,
            run_id,
            driver,
        );
    }

    pub fn timer_wheel(&self) -> &std::sync::OnceLock<Arc<boss_timer_wheel::TimerWheel>> {
        &self.inner.timer_wheel
    }

    pub fn spawn_driver_availability_broadcaster(&self) -> tokio::task::JoinHandle<()> {
        self.inner.spawn_driver_availability_broadcaster()
    }

    pub async fn broadcast_live_worker_states(&self) {
        self.inner.broadcast_live_worker_states().await;
    }

    pub fn set_hub_stream(&self, stream: Option<boss_engine_runtime::hub::HubStream>) {
        self.inner.set_hub_stream(stream);
    }

    pub async fn shutdown_workers(&self) {
        self.inner.shutdown_workers().await;
    }
}

#[async_trait::async_trait]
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
impl boss_engine_runtime::terminal_work_sweep::WorkerReaper for TestServer {
    async fn reap_terminal_worker(&self, run_id: &str) {
        let _ = self.inner.release_worker_pane(run_id).await;
    }
}

#[async_trait::async_trait]
impl boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper for TestServer {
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

pub fn test_server_state() -> (TestServer, tempfile::TempDir) {
    TestServer::new()
}

pub fn test_server_state_with_fakes() -> (TestServer, tempfile::TempDir) {
    TestServer::with_fakes()
}

pub fn test_server_state_with_overrides(overrides: ServerStateOverrides) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(overrides)
}

pub fn test_server_state_with_credentials(
    overrides: ServerStateOverrides,
    credentials: Credentials,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_credentials(overrides, credentials)
}

pub fn test_server_state_with_flag_registries(
    flags: Vec<boss_feature_flags::FeatureFlagSpec>,
    experiments: Vec<boss_feature_flags::ExperimentSpec>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(ServerStateOverrides {
        feature_flag_registries: Some((flags, experiments)),
        ..Default::default()
    })
}

pub(crate) fn source_collector_overrides(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> ServerStateOverrides {
    ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        source_packet_collector: Some(collector),
        branch_verifier: Some(branch_verifier),
        ..Default::default()
    }
}

pub fn test_server_state_with_source_collector(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(source_collector_overrides(collector, branch_verifier))
}

pub(crate) fn fakes_pr_detector_overrides(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
) -> ServerStateOverrides {
    ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        pr_detector: Some(pr_detector),
        branch_verifier,
        pr_state_checker: Some(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
        )),
        workspace_diff_verifier,
        ..Default::default()
    }
}

pub fn test_server_state_with_fakes_and_pr_detector(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
) -> (TestServer, tempfile::TempDir) {
    test_server_state_with_fakes_pr_detector_and_verifier(pr_detector, workspace_diff_verifier, None)
}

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

pub fn make_session_sink() -> Arc<SessionSink> {
    let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
    Arc::new(SessionSink::new(shutdown_tx, frontend_metrics::test_registry()))
}

pub fn topic_envelope(topic: &str, revision: u64) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push_with_revision(
        revision,
        FrontendEvent::TopicEvent {
            topic: topic.to_owned(),
            revision,
            origin_session_id: "test".to_owned(),
            origin_request_id: None,
            event: TopicEventPayload::WorkInvalidated {
                reason: "test".to_owned(),
                product_id: None,
                item_ids: vec![],
                class: boss_protocol::InvalidationClass::Structural,
            },
        },
    )
}

pub fn response_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::response(request_id.to_owned(), FrontendEvent::ProductsList { products: vec![] })
}

pub fn engine_request_envelope(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push(FrontendEvent::EngineRequest {
        request_id: request_id.to_owned(),
        request: EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
            run_id: "run-test".into(),
            slot_id: 1,
        }),
    })
}

pub async fn handle_frontend_connection(
    stream: UnixStream,
    server: TestServer,
    peer_pid: Option<libc::pid_t>,
) -> Result<()> {
    super::frontend_connection::handle_frontend_connection(stream, server.inner, peer_pid).await
}

pub async fn serve_frontend_connection(
    stream: UnixStream,
    server: TestServer,
    peer_pid: Option<libc::pid_t>,
    peer_process: Option<String>,
) -> (SessionEndReason, Result<()>) {
    super::frontend_connection::serve_frontend_connection(stream, server.inner, peer_pid, peer_process).await
}

pub async fn dispatch_request(ctx: Dispatch, request: FrontendRequest, bulk_read: bool) {
    super::dispatch::dispatch_request(ctx, request, bulk_read).await
}

pub mod dispatch {
    pub use super::dispatch_request;
}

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

pub fn build_engine_health_report(server: &TestServer) -> boss_protocol::EngineHealthReport {
    super::handler_helpers::build_engine_health_report(&server.inner)
}

pub mod read_admission {
    pub fn key(request: &boss_protocol::FrontendRequest) -> String {
        crate::app::read_admission::key(request)
    }

    pub fn read_lane(request: &boss_protocol::FrontendRequest) -> ReadLane {
        crate::app::read_admission::read_lane(request)
    }

    pub use boss_protocol::AdmissionLane as ReadLane;
}

pub use handlers::worker_events::{
    dispatch_live_worker_state, dispatch_probe_on_stop, dispatch_probe_reply_on_stop, dispatch_worker_event_fanout,
};

/// Exercise the production router with the same dispatch identity as socket ingress.
pub async fn handle_request(ctx: Dispatch, request: FrontendRequest) {
    dispatch_request(ctx, request, false).await;
}

pub use super::{PeerClass, ServeDependencies, ServeOverrides, serve_with_overrides};

pub mod background_confinement {
    pub use super::socket_peer::forbidden;
    use super::*;
    pub async fn child_requests(server: Arc<TestServer>, requests: &[serde_json::Value]) -> Vec<serde_json::Value> {
        socket_peer::child_requests(server.inner.clone(), requests).await
    }
    pub fn snapshot(server: &TestServer) -> Vec<String> {
        socket_peer::snapshot(&server.inner)
    }
}
