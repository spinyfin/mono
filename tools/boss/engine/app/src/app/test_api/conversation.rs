//! Coordinator conversation adapters for independent app suites.

use super::*;

pub type TestCoordinatorHandles = TestCoordinator;
pub type TestTmuxHandles = TestTmux;

impl TestServer {
    pub async fn refresh_decisions(&self, force: bool) {
        use crate::app::decision_notifications::DecisionNotifications;
        self.topic_broker.refresh_decisions(&self.work_db, force).await;
    }

    pub fn new_arc_with_credentials(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> Result<Arc<Self>> {
        let state = ServerState::new_arc_with_credentials(cfg, app_pid, control_token, overrides, credentials)?;
        Ok(Arc::new(wrap_state(state)))
    }

    pub fn live_worker_states_snapshot(&self) -> Vec<boss_protocol::LiveWorkerState> {
        self.inner.live_worker_states_snapshot()
    }

    pub fn from_runtime_config(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Self> {
        let state = ServerState::new_arc_with_credentials(cfg, app_pid, control_token, overrides, test_credentials())?;
        Ok(wrap_state(state))
    }

    pub fn new_arc_with_app_pid_and_merge_probe(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Self> {
        Self::from_runtime_config(cfg, app_pid, control_token, overrides)
    }

    pub fn dispatch_ctx_with_peer_pid(
        &self,
        sink: &Arc<SessionSink>,
        session_id: &str,
        request_id: &str,
        peer_pid: Option<libc::pid_t>,
    ) -> Dispatch {
        let mut ctx = self.dispatch_ctx(sink, session_id, request_id);
        ctx.peer_pid = peer_pid;
        ctx
    }

    pub async fn clear_app_session(&self) {
        *self.inner.app_session.lock().await = None;
    }

    pub fn classify_peer(&self, peer_pid: Option<libc::pid_t>) -> PeerClass {
        self.inner.classify_peer(peer_pid)
    }

    pub fn set_bg_coordinator_pid(&self, pid: Option<libc::pid_t>) {
        self.inner.set_bg_coordinator_pid(pid);
    }

    pub fn current_bg_coordinator_pid(&self) -> Option<libc::pid_t> {
        self.inner.current_bg_coordinator_pid()
    }

    pub fn bind_gatekeeper_event(&self, binding: Option<boss_work_db::gatekeeper_guard::GatekeeperBinding>) {
        self.inner.bind_gatekeeper_event(binding);
    }

    pub fn unbind_gatekeeper_event(&self, event_id: &str) {
        self.inner.unbind_gatekeeper_event(event_id);
    }

    pub fn coordinator_denial(
        &self,
        peer: &PeerClass,
        peer_pid: Option<libc::pid_t>,
        request: &FrontendRequest,
    ) -> Option<boss_protocol::WorkerTierDenial> {
        self.inner.coordinator_denial(peer, peer_pid, request)
    }

    pub fn worker_tier_denial(
        &self,
        peer: &PeerClass,
        request: &FrontendRequest,
    ) -> Option<boss_protocol::WorkerTierDenial> {
        self.inner.worker_tier_denial(peer, request)
    }

    pub fn worker_tier_denial_for_peer(
        &self,
        peer: &PeerClass,
        peer_pid: Option<libc::pid_t>,
        request: &FrontendRequest,
    ) -> Option<boss_protocol::WorkerTierDenial> {
        self.inner.worker_tier_denial_for_peer(peer, peer_pid, request)
    }

    pub fn coordinator_model(&self) -> String {
        self.inner.coordinator.model.clone()
    }

    pub fn coordinators_config_snapshot(&self) -> boss_protocol::CoordinatorsConfigSnapshot {
        self.inner.coordinators_config_snapshot()
    }

    pub fn coordinator_chat_failure_reason(&self) -> Option<String> {
        self.inner.coordinator_chat_failure_reason()
    }

    pub async fn sync_coordinator_usage_best_effort(&self, min_interval: Option<Duration>) {
        self.inner.sync_coordinator_usage_best_effort(min_interval).await;
    }

    pub fn tmux_from_program(&self, program: std::path::PathBuf) -> anyhow::Result<boss_tmux::Tmux> {
        self.inner.tmux_from_program(program)
    }

    pub fn coordinator_session_directory(&self) -> anyhow::Result<std::path::PathBuf> {
        self.inner.coordinator_session_directory()
    }

    pub fn coordinator_engine_socket(&self) -> Option<&std::path::Path> {
        self.inner.coordinator_engine_socket()
    }

    pub fn effective_coordinator_model(&self) -> String {
        self.inner.effective_coordinator_model()
    }

    pub fn set_coordinator_chat(&self, backend: Option<Arc<dyn boss_engine_coordinator_chat::ChatBackend>>) {
        self.inner.set_coordinator_chat(backend);
    }

    pub fn set_live_coordinator_chat_service(&self, service: Option<boss_engine_coordinator_chat::ChatService>) {
        self.inner.set_live_coordinator_chat_service(service);
    }

    pub fn set_test_chat_launch_overrides(
        &self,
        overrides: Option<boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext>,
    ) {
        self.inner.set_test_chat_launch_overrides(overrides);
    }

    pub fn coordinator_chat(&self) -> Option<Arc<dyn boss_engine_coordinator_chat::ChatBackend>> {
        self.inner.coordinator_chat()
    }

    pub fn live_coordinator_chat_service(&self) -> Option<boss_engine_coordinator_chat::ChatService> {
        self.inner.live_coordinator_chat_service()
    }

    pub fn coordinator_chat_store_root(&self) -> Option<std::path::PathBuf> {
        self.inner.coordinator_chat_store_root()
    }

    pub async fn install_coordinator_chat_service(
        &self,
        service: boss_engine_coordinator_chat::ChatService,
        lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) {
        ServerState::install_coordinator_chat_service(&self.inner, service, lifecycle_guard).await;
    }

    pub async fn clear_coordinator_chat_service(&self) {
        self.inner.clear_coordinator_chat_service().await;
    }

    pub async fn shutdown_coordinator_chat(&self) {
        self.inner.shutdown_coordinator_chat().await;
    }

    pub fn coordinator_chat_launch_context(
        &self,
        lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext {
        ServerState::coordinator_chat_launch_context(&self.inner, lifecycle_guard)
    }

    pub fn coordinator_has_draft(&self) -> Option<bool> {
        self.inner.coordinator_has_draft()
    }

    pub fn clear_coordinator_draft_state(&self) {
        self.inner.clear_coordinator_draft_state();
    }

    pub async fn record_selected_product(&self, session_id: &str, product_id: Option<String>) -> bool {
        self.inner.record_selected_product(session_id, product_id).await
    }

    pub fn conversation_redactor(&self) -> Arc<dyn boss_engine_coordinator_chat::ConversationRedactor> {
        self.inner.conversation_redactor()
    }

    pub fn set_conversation_redactor(&self, redactor: Arc<dyn boss_engine_coordinator_chat::ConversationRedactor>) {
        self.inner.set_conversation_redactor(redactor);
    }

    pub fn dispatch_worker_event_fanout<'a>(
        server: &'a Arc<TestServer>,
        event: &'a IncomingHookEvent,
    ) -> impl std::future::Future<Output = ()> + 'a {
        crate::app::worker_events::dispatch_worker_event_fanout(&server.inner, event)
    }

    pub fn dispatch_codex_unobserved_command_on_notification(server: &Arc<TestServer>, event: &IncomingHookEvent) {
        crate::app::worker_events::dispatch_codex_unobserved_command_on_notification(&server.inner, event);
    }
}

pub async fn handle_coordinator_chat(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_chat::handle_coordinator_chat(ctx, req).await;
}

pub async fn forward_chat_service_events(
    server: TestServer,
    service: boss_engine_coordinator_chat::ChatService,
    pushes: tokio::sync::broadcast::Receiver<boss_engine_coordinator_chat::ChatPush>,
    history_archiver: crate::app::coordinator_history::LiveHistoryArchiver,
) {
    crate::app::coordinator_chat::forward_chat_service_events(server.inner, service, pushes, history_archiver).await;
}

pub async fn handle_subscribe(ctx: Dispatch, req: FrontendRequest) {
    crate::app::subscriptions::handle_subscribe(ctx, req).await;
}

pub async fn handle_list_coordinator_guidance(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_guidance::handle_list_coordinator_guidance(ctx, req).await;
}

pub async fn handle_get_coordinator_handoff(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_handoff::handle_get_coordinator_handoff(ctx, req).await;
}

pub async fn handle_set_coordinator_handoff(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_handoff::handle_set_coordinator_handoff(ctx, req).await;
}

pub async fn handle_verify_coordinator_reset_request(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_handoff::handle_verify_coordinator_reset_request(ctx, req).await;
}

pub async fn deliver_authorization(
    server: TestServer,
    trigger: &'static str,
) -> boss_protocol::CoordinatorHandoffAuthorizationDelivery {
    crate::app::coordinator_handoff::deliver_authorization(server.inner, trigger).await
}

pub async fn handle_recreate_coordinator(ctx: Dispatch, req: FrontendRequest) {
    crate::app::sessions::handle_recreate_coordinator(ctx, req).await;
}

pub async fn handle_register_app_session(ctx: Dispatch, req: FrontendRequest) {
    crate::app::sessions::handle_register_app_session(ctx, req).await;
}

pub async fn attach_coordinator_to_registered_app(server: TestServer) {
    crate::app::sessions::attach_coordinator_to_registered_app(server.inner).await;
}

pub async fn refresh_coordinator_pid(
    server: &TestServer,
    tmux: &boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
) {
    crate::app::sessions::refresh_coordinator_pid(&server.inner, tmux, record).await;
}

pub fn maybe_rotate_coordinator_for_context_size_at(
    server: TestServer,
    tmux: boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    now_epoch_s: i64,
) -> Option<tokio::task::JoinHandle<()>> {
    crate::app::sessions::maybe_rotate_coordinator_for_context_size_at(server.inner, tmux, record, now_epoch_s)
}

pub async fn handle_set_setting(ctx: Dispatch, req: FrontendRequest) {
    crate::app::engine_meta::handle_set_setting(ctx, req).await;
}

pub async fn handle_get_coordinator_conversation(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_conversation::handle_get_coordinator_conversation(ctx, req).await;
}

pub async fn handle_report_coordinator_draft_state(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_auto_upgrade::handle_report_coordinator_draft_state(ctx, req).await;
}

pub async fn handle_read_ci_job_log(ctx: Dispatch, req: FrontendRequest) {
    crate::app::ci_jobs::handle_read_ci_job_log(ctx, req).await;
}


pub async fn evaluate_idle_auto_upgrade_at(
    server: &TestServer,
    record: &boss_work_db::CoordinatorTmuxRecord,
    pending: &crate::app::coordinator_auto_upgrade::PendingCoordinatorUpgrade,
    now: Instant,
    threshold: Duration,
) -> bool {
    crate::app::coordinator_auto_upgrade::evaluate_idle_auto_upgrade_at(&server.inner, record, pending, now, threshold).await
}

pub async fn run_idle_auto_upgrade_if_due(
    server: &TestServer,
    tmux: &boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    pending: &crate::app::coordinator_auto_upgrade::PendingCoordinatorUpgrade,
    now: Instant,
    threshold: Duration,
) -> bool {
    crate::app::coordinator_auto_upgrade::run_idle_auto_upgrade_if_due(&server.inner, tmux, record, pending, now, threshold)
        .await
}

pub fn coordinator_chat_media_root(server: &TestServer) -> Option<std::path::PathBuf> {
    crate::app::coordinator_history::coordinator_chat_media_root(&server.inner)
}

pub fn live_session_metadata(server: &TestServer, generation_id: &str) -> boss_work_db::CoordinatorHistorySessionInput {
    crate::app::coordinator_history::live_session_metadata(&server.inner, generation_id)
}

pub async fn run_startup_history_import(
    server: &TestServer,
    is_test_fixture: bool,
) -> Result<crate::app::coordinator_history::HistoryImportReport> {
    crate::app::coordinator_history::run_startup_history_import(&server.inner, is_test_fixture).await
}

pub async fn spawn_startup_history_import(server: TestServer, is_test_fixture: bool) -> tokio::task::JoinHandle<()> {
    crate::app::coordinator_history::spawn_startup_history_import(server.inner, is_test_fixture).await
}

pub fn live_history_archiver(
    server: &TestServer,
    generation_id: &str,
) -> (
    crate::app::coordinator_history::LiveHistoryArchiver,
    tokio::task::JoinHandle<()>,
) {
    crate::app::coordinator_history::LiveHistoryArchiver::new(server.inner.clone(), generation_id)
}

pub mod coordinator_chat {
    pub use crate::app::{forward_chat_service_events, handle_coordinator_chat};
}

pub mod coordinator_guidance {
    pub use crate::app::handle_list_coordinator_guidance;
}

pub mod coordinator_handoff {
    pub use crate::app::coordinator_handoff::{
        PENDING_COALESCE_WINDOW, authorization_prompt, redact_inline_handoff_text, redact_rejected_caller_argv,
        rejected_caller_details,
    };
    pub use crate::app::{
        deliver_authorization, handle_get_coordinator_handoff, handle_set_coordinator_handoff,
        handle_verify_coordinator_reset_request,
    };
}

pub mod coordinator_history {
    pub use crate::app::coordinator_history::{
        COORDINATOR_CHAT_MEDIA_DIR_NAME, HistoryImportReport, HistoryImportSourceOverrides, HistoryImportSources,
        LiveHistoryArchiver, archive_live_items_blocking, import_sources_blocking,
    };
    pub use crate::app::{
        coordinator_chat_media_root, live_history_archiver, live_session_metadata, run_startup_history_import,
        spawn_startup_history_import,
    };
}

pub mod coordinator_auto_upgrade {
    pub use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade,
    };
    pub use crate::app::{
        evaluate_idle_auto_upgrade_at, handle_report_coordinator_draft_state, run_idle_auto_upgrade_if_due,
    };
}

pub mod coordinator_conversation {
    pub use crate::app::handle_get_coordinator_conversation;
}

pub mod sessions {
    pub use crate::app::{
        attach_coordinator_to_registered_app, handle_recreate_coordinator, handle_register_app_session,
        maybe_rotate_coordinator_for_context_size_at, refresh_coordinator_pid,
    };
}

pub mod subscriptions {
    pub use crate::app::handle_subscribe;
}



pub mod ci_jobs {
    pub use crate::app::handle_read_ci_job_log;
}
