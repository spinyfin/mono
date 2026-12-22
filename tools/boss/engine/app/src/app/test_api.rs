//! Narrow test-server API for independent app suites.
//!
//! [`TestServer`] wraps private [`super::ServerState`] and hands tests clones
//! of the shared Arc service handles under the names they already use. Public
//! signatures never mention `ServerState`. Compiled into the app fixture rlib
//! (`feature = "test-support"`) and into remaining in-crate `app_test`.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use anyhow::Result;
use boss_engine_completion::WorkerCompletionHandler;
use boss_engine_dispatch::coordinator::ExecutionCoordinator;
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_runtime::config::RuntimeConfig;
use boss_event_bus::EventBus;
use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::{
    EngineToAppRequest, EngineToAppResponse, FrontendEvent, FrontendEventEnvelope, FrontendRequest, TopicEventPayload,
};
use boss_rpc_session_queue::session_queue::{SessionSink, TopicBroker};
use boss_work_db::WorkDb;
use tokio::net::UnixStream;
use tokio::sync::oneshot;

mod board_dispatch;
pub use board_dispatch::*;
pub mod proposal_fixtures;
pub mod proposal_prelude;
pub mod proposal_probes;
pub mod proposal_server;
pub(in crate::app) mod socket_peer;
pub mod tmux_stub;
use super::{BrokerExecutionPublisher, Credentials, ServerState};

pub use super::{AppChannelHealth, AppChannelHealthSnapshot, Dispatch, SendToAppError, ServerStateOverrides};
pub use boss_rpc_handler_context::send_response;
pub use boss_rpc_session_queue::frontend_metrics;
pub use boss_rpc_session_queue::session_end;
pub use boss_rpc_session_queue::session_end::{SessionEndReason, read_error_is_peer_disconnect};
pub use boss_rpc_work_catalog::{ideas, products, projects};

/// Opaque server fixture. Clones of shared service handles are public under
/// the names in-crate tests already use; [`ServerState`] stays private.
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
    pub dispatch_events: Arc<dyn boss_dispatch_events::DispatchEventSink>,
    pub dispatch_event_root: std::path::PathBuf,
    pub spawn_health: Arc<boss_engine_runtime::spawn_health::SpawnHealthTracker>,
    pub worker_registry: boss_engine_runtime::worker_registry::WorkerRegistry,
    pub feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    pub settings: Arc<boss_engine_runtime::settings::SettingsStore>,
    pub wait_registry: Arc<boss_engine_completion::wait_registry::WaitRegistry>,
    pub staged_unobserved_commands: Arc<boss_engine_completion::codex_unobserved_command::UnobservedCommandTracker>,
    pub hold_registry: Arc<boss_engine_completion::hold_registry::HoldRegistry>,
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

fn wrap(state: Arc<ServerState>) -> TestServer {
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
        dispatch_events: state.dispatch_events.clone(),
        dispatch_event_root: state.dispatch_event_root.clone(),
        spawn_health: state.spawn_health.clone(),
        worker_registry: state.worker_registry.clone(),
        feature_flags: state.feature_flags.clone(),
        settings: state.settings.clone(),
        wait_registry: state.wait_registry.clone(),
        hold_registry: state.hold_registry.clone(),
        staged_unobserved_commands: state.background.staged_unobserved_commands.clone(),
        inner: state,
    }
}

impl TestServer {
    pub async fn refresh_decisions(&self, force: bool) {
        use super::decision_notifications::DecisionNotifications;
        self.topic_broker.refresh_decisions(&self.work_db, force).await;
    }

    pub fn with_credentials(overrides: ServerStateOverrides, credentials: Credentials) -> (Self, tempfile::TempDir) {
        let (state, temp) = build_server_state(overrides, credentials);
        (wrap(state), temp)
    }

    pub fn new_arc_with_app_pid_and_merge_probe(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Arc<Self>> {
        Self::new_arc_with_credentials(cfg, app_pid, control_token, overrides, test_credentials())
    }

    pub fn new_arc_with_credentials(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> Result<Arc<Self>> {
        let state = ServerState::new_arc_with_credentials(cfg, app_pid, control_token, overrides, credentials)?;
        Ok(Arc::new(wrap(state)))
    }

    pub fn set_boss_pid(&self, pid: libc::pid_t) {
        self.inner.set_boss_pid(pid);
    }
    pub fn set_bg_coordinator_pid(&self, pid: Option<libc::pid_t>) {
        self.inner.set_bg_coordinator_pid(pid);
    }
    pub fn bind_gatekeeper_event(&self, binding: Option<boss_work_db::gatekeeper_guard::GatekeeperBinding>) {
        self.inner.bind_gatekeeper_event(binding);
    }
    pub fn classify_peer(&self, pid: Option<libc::pid_t>) -> super::PeerClass {
        self.inner.classify_peer(pid)
    }
    pub fn live_worker_states_snapshot(&self) -> Vec<boss_protocol::LiveWorkerState> {
        self.inner.live_worker_states_snapshot()
    }
    pub fn set_app_pid(&self, pid: libc::pid_t) {
        *self.inner.app_pid.lock().unwrap() = Some(pid);
    }

    pub fn new() -> (Self, tempfile::TempDir) {
        Self::with_overrides(ServerStateOverrides::default())
    }

    pub fn with_overrides(overrides: ServerStateOverrides) -> (Self, tempfile::TempDir) {
        let (state, temp) = build_server_state(overrides, test_credentials());
        (wrap(state), temp)
    }

    pub fn with_fakes() -> (Self, tempfile::TempDir) {
        Self::with_overrides(ServerStateOverrides {
            cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
            execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
            ..Default::default()
        })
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
    pub fn dispatch_ctx(&self, sink: &Arc<SessionSink>, session_id: &str, request_id: &str) -> Dispatch {
        Dispatch::builder()
            .server_state(self.inner.clone())
            .work_db(self.work_db.clone())
            .sink(sink.clone())
            .session_id(session_id)
            .request_id(request_id)
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build()
    }

    /// [`dispatch_ctx`] with a snapshot query connection, matching the
    /// freshness tests that hold the shared writer while a handler reads.
    pub fn dispatch_ctx_with_query_connection(
        &self,
        sink: &Arc<SessionSink>,
        session_id: &str,
        request_id: &str,
    ) -> Dispatch {
        Dispatch::builder()
            .server_state(self.inner.clone())
            .work_db(Arc::new(self.work_db.query_connection().unwrap()))
            .sink(sink.clone())
            .session_id(session_id)
            .request_id(request_id)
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

pub mod executions {
    pub use super::handle_execution_transcript;
}

pub async fn handle_execution_transcript(ctx: Dispatch, req: FrontendRequest) {
    super::executions::handle_execution_transcript(ctx, req).await
}

pub async fn handle_delete_work_item(ctx: Dispatch, req: FrontendRequest) {
    super::work_items::handle_delete_work_item(ctx, req).await
}

pub async fn handle_set_task_doc_pointer(ctx: Dispatch, req: FrontendRequest) {
    super::work_items::handle_set_task_doc_pointer(ctx, req).await
}

pub async fn handle_get_work_runtime_patch(ctx: Dispatch, req: FrontendRequest) {
    super::work_items::handle_get_work_runtime_patch(ctx, req).await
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
}

pub mod work_items {
    pub use super::{handle_delete_work_item, handle_get_work_runtime_patch, handle_set_task_doc_pointer};
}

/// Exercise the production router with the same dispatch identity as socket ingress.
pub async fn handle_request(ctx: Dispatch, request: FrontendRequest) {
    dispatch_request(ctx, request, false).await;
}

pub use super::{PeerClass, ServeDependencies, ServeOverrides, serve_with_overrides};

pub mod worker_events {
    use super::*;
    use boss_engine_runtime::events_socket::IncomingHookEvent;
    /// Return the real fan-out future without an async adapter so stack-size
    /// regressions measure the production future itself.
    pub fn dispatch_worker_event_fanout<'a>(
        server: &'a Arc<TestServer>,
        event: &'a IncomingHookEvent,
    ) -> impl std::future::Future<Output = ()> + 'a {
        super::super::worker_events::dispatch_worker_event_fanout(&server.inner, event)
    }
    pub fn dispatch_codex_unobserved_command_on_notification(server: &Arc<TestServer>, event: &IncomingHookEvent) {
        super::super::worker_events::dispatch_codex_unobserved_command_on_notification(&server.inner, event);
    }
}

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
