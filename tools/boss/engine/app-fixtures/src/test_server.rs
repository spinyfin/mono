//! Owned `TestServer` wrapper, fake credentials, fixture constructors, and
//! worker/proposal/runtime helper-trait adapters.

use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Result;
use boss_engine_app::app::test_api::{
    self, Credentials, ServerStateOverrides, SessionEndReason, TestServer as InnerTestServer,
};
use boss_engine_app_test_support::credentials::MemoryCredentialStore;
use boss_engine_runtime::config::RuntimeConfig;
use boss_protocol::{EngineToAppResponse, FrontendRequest};
use boss_work_db::WorkDb;
use tokio::net::UnixStream;

/// Owned wrapper around [`InnerTestServer`] so orphan rules permit
/// implementing `boss_engine_app_test_support` helper traits on it without
/// adding fixture-recipe crates to `boss_engine_app`.
#[derive(Clone)]
pub struct TestServer(InnerTestServer);

static RUNTIME_FLAGS_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_runtime_flags_for_test() -> MutexGuard<'static, ()> {
    RUNTIME_FLAGS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Deref for TestServer {
    type Target = InnerTestServer;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TestServer {
    pub fn from_inner(inner: InnerTestServer) -> Self {
        Self(inner)
    }

    pub fn as_inner(&self) -> &InnerTestServer {
        &self.0
    }

    pub fn into_inner(self) -> InnerTestServer {
        self.0
    }

    pub fn new() -> (Self, tempfile::TempDir) {
        Self::with_overrides(ServerStateOverrides::default())
    }

    pub fn with_overrides(overrides: ServerStateOverrides) -> (Self, tempfile::TempDir) {
        Self::with_credentials(overrides, test_credentials())
    }

    pub fn with_credentials(
        mut overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> (Self, tempfile::TempDir) {
        let temp = boss_engine_app_test_support::server_config::prepare_server(&mut overrides.work_db);
        overrides
            .run_cost_capture
            .get_or_insert_with(|| Arc::new(boss_engine_runtime::run_cost::RunCostCapture::new()));
        let cfg = crate::service_adapters::config_at(temp.path());
        let _runtime_flags = lock_runtime_flags_for_test();
        let inner = InnerTestServer::from_config_with_credentials(cfg, None, None, overrides, credentials).unwrap();
        (Self(inner), temp)
    }

    pub fn with_fakes() -> (Self, tempfile::TempDir) {
        Self::with_overrides(crate::service_adapters::with_fakes())
    }

    pub fn from_config(cfg: Arc<RuntimeConfig>, overrides: ServerStateOverrides) -> Self {
        Self::from_config_with_pids(cfg, None, overrides)
    }

    pub fn from_config_with_pids(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        overrides: ServerStateOverrides,
    ) -> Self {
        let _runtime_flags = lock_runtime_flags_for_test();
        let inner =
            InnerTestServer::from_config_with_credentials(cfg, app_pid, None, overrides, test_credentials()).unwrap();
        Self(inner)
    }

    pub fn from_runtime_config(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Self> {
        let _runtime_flags = lock_runtime_flags_for_test();
        let inner =
            InnerTestServer::from_config_with_credentials(cfg, app_pid, control_token, overrides, test_credentials())?;
        Ok(Self(inner))
    }

    pub fn try_from_config(cfg: Arc<RuntimeConfig>) -> Result<Self> {
        let _runtime_flags = lock_runtime_flags_for_test();
        let inner = InnerTestServer::from_config_with_credentials(
            cfg,
            None,
            None,
            ServerStateOverrides::default(),
            test_credentials(),
        )?;
        Ok(Self(inner))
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
        let _runtime_flags = lock_runtime_flags_for_test();
        let inner = InnerTestServer::from_config_with_credentials(cfg, app_pid, control_token, overrides, credentials)?;
        Ok(Arc::new(Self(inner)))
    }
}

/// Scheduler, live-state and fault-injection controls.
impl TestServer {
    pub fn set_worker_activity(&self, slot_id: u8, activity: boss_protocol::WorkerActivity) {
        self.0
            .live_worker_states
            .__fixture_control()
            .set_activity(slot_id, activity);
    }

    /// Hold run-cost persistence in its transient-failure path while `blocked`.
    pub fn set_run_cost_persist_blocked(&self, blocked: bool) {
        self.0.run_cost_capture.__fixture_control().set_persist_blocked(blocked);
    }

    /// Run one pass over the ready queue. The result is the scheduler's
    /// reason for stopping.
    pub async fn drain_ready_queue(&self) -> impl Copy + Eq + std::fmt::Debug + use<> {
        self.0
            .execution_coordinator
            .__fixture_control()
            .drain_ready_queue()
            .await
    }

    /// Hold an in-flight dispatch for `execution` until the result is dropped.
    #[must_use = "dropping the reservation releases it"]
    pub fn reserve_board_dispatch(&self, execution: &boss_protocol::WorkExecution) -> impl Sized + use<> {
        self.0
            .execution_coordinator
            .__fixture_control()
            .reserve_board_dispatch(execution)
    }

    /// Enter forced dispatch at the claim step, after the caller's preparation.
    pub async fn force_dispatch_at_claim(
        &self,
        execution_id: &str,
        input: boss_protocol::RequestExecutionInput,
        admission: boss_execution_contracts::DispatchAdmission,
    ) -> Result<()> {
        self.0
            .execution_coordinator
            .__fixture_control()
            .force_dispatch_at_claim(execution_id, input, admission)
            .await
    }

    pub fn fail_next_claimed_status_lookup(&self, error: impl Into<String>) {
        self.0
            .execution_coordinator
            .__fixture_control()
            .fail_next_claimed_status_lookup(error);
    }
}

pub fn test_credentials() -> Credentials {
    Credentials {
        github: Arc::new(MemoryCredentialStore::default()),
        trunk: Arc::new(MemoryCredentialStore::default()),
    }
}

pub fn source_collector_overrides(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> ServerStateOverrides {
    crate::service_adapters::with_source_collector(collector, branch_verifier)
}

pub fn fakes_pr_detector_overrides(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
) -> ServerStateOverrides {
    crate::service_adapters::with_pr_detector(pr_detector, workspace_diff_verifier, branch_verifier)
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
    let mut overrides = ServerStateOverrides::default();
    overrides.feature_flag_registries = Some((flags, experiments));
    TestServer::with_overrides(overrides)
}

pub fn test_server_state_with_source_collector(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(source_collector_overrides(collector, branch_verifier))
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

pub fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(crate::service_adapters::with_pr_state_checker(checker))
}

// By-value wrappers for opaque test_api functions that take `TestServer`.
pub async fn handle_frontend_connection(
    stream: UnixStream,
    server: TestServer,
    peer_pid: Option<libc::pid_t>,
) -> Result<()> {
    test_api::handle_frontend_connection(stream, server.0, peer_pid).await
}

pub async fn serve_frontend_connection(
    stream: UnixStream,
    server: TestServer,
    peer_pid: Option<libc::pid_t>,
    peer_process: Option<String>,
) -> (SessionEndReason, Result<()>) {
    test_api::serve_frontend_connection(stream, server.0, peer_pid, peer_process).await
}

pub async fn forward_chat_service_events(
    server: TestServer,
    service: boss_engine_coordinator_chat::ChatService,
    pushes: tokio::sync::broadcast::Receiver<boss_engine_coordinator_chat::ChatPush>,
    history_archiver: test_api::coordinator_history::LiveHistoryArchiver,
) {
    test_api::forward_chat_service_events(server.0, service, pushes, history_archiver).await;
}

pub async fn deliver_authorization(
    server: TestServer,
    trigger: &'static str,
) -> boss_protocol::CoordinatorHandoffAuthorizationDelivery {
    test_api::deliver_authorization(server.0, trigger).await
}

pub async fn attach_coordinator_to_registered_app(server: TestServer) {
    test_api::attach_coordinator_to_registered_app(server.0).await;
}

pub fn maybe_rotate_coordinator_for_context_size_at(
    server: TestServer,
    tmux: boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    now_epoch_s: i64,
) -> Option<tokio::task::JoinHandle<()>> {
    test_api::maybe_rotate_coordinator_for_context_size_at(server.0, tmux, record, now_epoch_s)
}

pub async fn spawn_startup_history_import(server: TestServer, is_test_fixture: bool) -> tokio::task::JoinHandle<()> {
    test_api::spawn_startup_history_import(server.0, is_test_fixture).await
}

pub mod coordinator_chat {
    pub use super::forward_chat_service_events;
    pub use boss_engine_app::app::test_api::handle_coordinator_chat;
}

pub mod coordinator_handoff {
    pub use super::deliver_authorization;
    pub use boss_engine_app::app::test_api::coordinator_handoff::{
        PENDING_COALESCE_WINDOW, authorization_prompt, handle_get_coordinator_handoff, handle_set_coordinator_handoff,
        handle_verify_coordinator_reset_request, redact_inline_handoff_text, redact_rejected_caller_argv,
        rejected_caller_details,
    };
}

pub mod coordinator_history {
    pub use super::spawn_startup_history_import;
    pub use boss_engine_app::app::test_api::coordinator_history::{
        COORDINATOR_CHAT_MEDIA_DIR_NAME, HistoryImportReport, HistoryImportSourceOverrides, HistoryImportSources,
        LiveHistoryArchiver, archive_live_items_blocking, coordinator_chat_media_root, import_sources_blocking,
        live_history_archiver, live_session_metadata, run_startup_history_import,
    };
}

pub mod sessions {
    pub use super::{attach_coordinator_to_registered_app, maybe_rotate_coordinator_for_context_size_at};
    pub use boss_engine_app::app::test_api::sessions::{
        handle_recreate_coordinator, handle_register_app_session, refresh_coordinator_pid,
    };
}

// Helper-trait adapters from boss_engine_app_test_support.
#[async_trait::async_trait]
impl boss_engine_app_test_support::worker_fixture::WorkerFixture for TestServer {
    fn work_db(&self) -> &Arc<WorkDb> {
        &self.0.work_db
    }
    fn register_worker(&self, pid: libc::pid_t, run: String) {
        self.0.worker_registry.register(pid, run);
    }
    fn register_run_slot(&self, run: &str, slot: u8) {
        self.0.worker_registry.register_run_slot(run, slot);
    }
    fn register_tmux_run_slot(&self, run: &str, slot: u8, session: &str) {
        self.0.worker_registry.register_tmux_run_slot(run, slot, session);
    }
    fn register_spawn(&self, slot: u8, run: String, model: &str, pid: i32) {
        self.0.live_worker_states.register_spawn(slot, run, model, pid, None);
    }
    fn set_worker_activity(&self, slot: u8, activity: boss_protocol::WorkerActivity) {
        self.0
            .live_worker_states
            .__fixture_control()
            .set_activity(slot, activity);
    }
    fn worker_activity(&self, slot: u8) -> Option<boss_protocol::WorkerActivity> {
        self.0.live_worker_states.get(slot).map(|state| state.activity)
    }
    fn apply_worker_event(&self, slot: u8, event: &boss_protocol::WorkerEvent) {
        self.0.live_worker_states.apply_event(slot, event);
    }
    fn worker_event_sender(&self) -> boss_engine_app_test_support::worker_fixture::WorkerEventSender {
        let registry = self.0.live_worker_states.clone();
        Arc::new(move |slot, event| {
            registry.apply_event(slot, &event);
        })
    }
    fn preserve_workspace(&self, execution: &str) {
        boss_engine_runtime::test_support::preserve_test_workspace(&self.0.work_db, execution);
    }

    fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux) {
        self.0.set_tmux_override_for_test(tmux);
    }
    fn set_delivery_tmux(&self, tmux: boss_tmux::Tmux) {
        *self.0.delivery_tmux_override().write().unwrap() = Some(tmux);
    }
    async fn deliver_app_response(&self, session: &str, request: &str, response: EngineToAppResponse) {
        self.0.deliver_app_response(session, request, response).await;
    }
}

#[async_trait::async_trait]
impl boss_engine_app_test_support::worker_fixture::ProbeFixture for TestServer {
    fn clone_probe_fixture(&self) -> Arc<dyn boss_engine_app_test_support::worker_fixture::ProbeFixture> {
        Arc::new(self.clone())
    }
    async fn dispatch_live_worker_state(&self, event: boss_protocol::WorkerEvent, run: Option<String>) {
        let incoming = crate::hook_event(event, run, None);
        test_api::worker_routes::worker_events::dispatch_live_worker_state(&self.0, &incoming).await;
    }
    fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState> {
        self.0.probe_lifecycle_state(probe_id)
    }
    fn probe_record_debug(&self, probe_id: &str) -> String {
        format!("{:?}", self.0.worker_probe_record(probe_id))
    }
}

#[async_trait::async_trait]
impl boss_engine_app_test_support::proposal_contract::ProposalServer for TestServer {
    fn with_pr_state_checker(checker: Arc<dyn boss_work_db::PrStateChecker>) -> (Arc<Self>, tempfile::TempDir) {
        crate::proposal_support::proposal_server::test_server_state_with_pr_state_checker(checker)
    }

    type Session = crate::session_adapter::Session;
    fn make_session() -> Self::Session {
        crate::session_adapter::Session(crate::session_adapter::make_session_sink())
    }
    fn with_live_chore_services() -> (
        Arc<Self>,
        tempfile::TempDir,
        Arc<boss_engine_app_test_support::proposal_fakes::HeadRef>,
    ) {
        let verifier = Arc::new(crate::proposal_fakes::SettableHeadRefVerifier::default());
        let (state, dir) =
            crate::proposal_support::proposal_server::test_server_state_with_fakes_pr_detector_and_verifier(
                Arc::new(crate::proposal_fakes::FixedPrDetector(
                    boss_engine_completion::PrStatus::None,
                )),
                Some(Arc::new(crate::proposal_fakes::EmptyProposalWorkspace)),
                Some(verifier.clone()),
            );
        (state, dir, verifier.0.clone())
    }
    fn report_pr_created(&self, execution: &str, url: &str) {
        boss_work_db::report_pr_created(&self.work_db, execution, url);
    }

    fn set_fixture_flag(&self, name: &str, enabled: bool) -> anyhow::Result<()> {
        self.0.feature_flags.set(name, enabled)
    }

    async fn dispatch_fixture_request(
        &self,
        sink: &Self::Session,
        peer_pid: Option<libc::pid_t>,
        request: FrontendRequest,
    ) {
        let ctx = self
            .0
            .dispatch_ctx_with_peer(&sink.0, "session-test", "req-1", peer_pid);
        test_api::dispatch_request(ctx, request, false).await;
    }
}

// Runtime trait adapters forwarded to the inner opaque TestServer via the
// shared macro defined in `boss_engine_app::app::test_api::worker_traits`.
boss_engine_app::forward_test_server_runtime_traits!(TestServer, this => &this.0);
