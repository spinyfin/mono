//! Coordinator conversation adapters for independent app suites.

use super::*;

impl TestServer {
    #[cfg(test)]
    pub fn from_runtime_config(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Self> {
        let state = ServerState::new_arc_with_credentials(cfg, app_pid, control_token, overrides, test_credentials())?;
        Ok(wrap_state(state))
    }

    /// Fixture-only forwarder of the production `dispatch_ctx_with_peer_pid` operation. Shipped
    /// binaries must not call this.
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

    /// Fixture-only forwarder of the production `clear_app_session` operation. Shipped binaries
    /// must not call this.
    pub async fn clear_app_session(&self) {
        *self.inner.app_session.lock().await = None;
    }

    /// Fixture-only forwarder of the production `unbind_gatekeeper_event` operation. Shipped
    /// binaries must not call this.
    pub fn unbind_gatekeeper_event(&self, event_id: &str) {
        self.inner.unbind_gatekeeper_event(event_id);
    }

    /// Fixture-only forwarder of the production `coordinator_denial` operation. Shipped binaries
    /// must not call this.
    pub fn coordinator_denial(
        &self,
        peer: &PeerClass,
        peer_pid: Option<libc::pid_t>,
        request: &FrontendRequest,
    ) -> Option<boss_protocol::WorkerTierDenial> {
        self.inner.coordinator_denial(peer, peer_pid, request)
    }

    /// The client API's local admission check, as the gRPC server calls it.
    pub fn client_api_admission(
        &self,
        peer_pid: Option<libc::pid_t>,
        verb: &str,
        access: boss_protocol::CoordinatorAccess,
        is_read: bool,
    ) -> Result<(), String> {
        let runtime = crate::app::operator_runtime::AppOperatorRuntime {
            state: self.inner.clone(),
        };
        boss_client_grpc::LocalOperationAdmission::admit(&runtime, peer_pid, verb, access, is_read)
    }

    /// Fixture-only forwarder of the production `worker_tier_denial_for_peer` operation. Shipped
    /// binaries must not call this.
    pub fn worker_tier_denial_for_peer(
        &self,
        peer: &PeerClass,
        peer_pid: Option<libc::pid_t>,
        request: &FrontendRequest,
    ) -> Option<boss_protocol::WorkerTierDenial> {
        self.inner.worker_tier_denial_for_peer(peer, peer_pid, request)
    }

    /// Fixture-only forwarder of the production `coordinator_model` operation. Shipped binaries
    /// must not call this.
    pub fn coordinator_model(&self) -> String {
        self.inner.coordinator.model.clone()
    }

    /// Fixture-only forwarder of the production `coordinators_config_snapshot` operation. Shipped
    /// binaries must not call this.
    pub fn coordinators_config_snapshot(&self) -> boss_protocol::CoordinatorsConfigSnapshot {
        self.inner.coordinators_config_snapshot()
    }

    /// Fixture-only forwarder of the production `coordinator_chat_failure_reason` operation.
    /// Shipped binaries must not call this.
    pub fn coordinator_chat_failure_reason(&self) -> Option<String> {
        self.inner.coordinator_chat_failure_reason()
    }

    /// Fixture-only forwarder of the production `sync_coordinator_usage_best_effort` operation.
    /// Shipped binaries must not call this.
    pub async fn sync_coordinator_usage_best_effort(&self, min_interval: Option<Duration>) {
        self.inner.sync_coordinator_usage_best_effort(min_interval).await;
    }

    /// Fixture-only forwarder of the production `tmux_from_program` operation. Shipped binaries
    /// must not call this.
    pub fn tmux_from_program(&self, program: std::path::PathBuf) -> anyhow::Result<boss_tmux::Tmux> {
        self.inner.tmux_from_program(program)
    }

    /// Fixture-only forwarder of the production `coordinator_session_directory` operation. Shipped
    /// binaries must not call this.
    pub fn coordinator_session_directory(&self) -> anyhow::Result<std::path::PathBuf> {
        self.inner.coordinator_session_directory()
    }

    /// Fixture-only forwarder of the production `coordinator_engine_socket` operation. Shipped
    /// binaries must not call this.
    pub fn coordinator_engine_socket(&self) -> Option<&std::path::Path> {
        self.inner.coordinator_engine_socket()
    }

    /// Fixture-only forwarder of the production `effective_coordinator_model` operation. Shipped
    /// binaries must not call this.
    pub fn effective_coordinator_model(&self) -> String {
        self.inner.effective_coordinator_model()
    }

    /// Replace the main coordinator chat backend. Fixture-only; does not spawn the topic forwarder.
    pub fn set_coordinator_chat(&self, backend: Option<Arc<dyn boss_engine_coordinator_chat::ChatBackend>>) {
        self.inner.set_coordinator_chat(backend);
    }

    /// Install a live `ChatService` on the main coordinator without spawning the topic forwarder.
    pub fn set_live_coordinator_chat_service(&self, service: Option<boss_engine_coordinator_chat::ChatService>) {
        self.inner.set_live_coordinator_chat_service(service);
    }

    /// Override chat launch settings for the main coordinator. `None` restores production
    /// derivation (bundled adapter, default generation store, no host-socket override).
    pub fn set_test_chat_launch_overrides(
        &self,
        overrides: Option<boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext>,
    ) {
        self.inner.set_test_chat_launch_overrides(overrides);
    }

    /// Pin chat launch context and Claude config home for one coordinator instance. Unset slots use
    /// production homes and the default `ChatLaunchContext` derivation.
    pub fn set_test_instance_launch_overrides(
        &self,
        instance_id: &str,
        overrides: boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext,
        claude_home: std::path::PathBuf,
    ) {
        self.inner
            .set_test_instance_launch_overrides(instance_id, overrides, claude_home);
    }

    /// Fixture-only forwarder of the production `ensure_coordinator_instance` operation. Shipped
    /// binaries must not call this.
    pub async fn ensure_coordinator_instance(
        &self,
        instance_id: &boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId,
    ) -> Result<boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome> {
        self.inner.ensure_coordinator_instance(instance_id).await
    }

    /// Fixture-only forwarder of the production `recreate_coordinator_instance` operation. Shipped
    /// binaries must not call this.
    pub async fn recreate_coordinator_instance(
        &self,
        instance_id: &boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId,
        expected_generation_id: &str,
    ) -> Result<boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome> {
        self.inner
            .recreate_coordinator_instance(instance_id, expected_generation_id)
            .await
    }

    /// Fixture-only forwarder of the production `live_coordinator_chat_service_for_instance`
    /// operation. Shipped binaries must not call this.
    pub fn live_coordinator_chat_service_for_instance(
        &self,
        instance_id: &str,
    ) -> Option<boss_engine_coordinator_chat::ChatService> {
        self.inner.live_coordinator_chat_service_for_instance(instance_id)
    }

    /// Fixture-only forwarder of the production `refresh_secondary_coordinator_pids` operation.
    /// Shipped binaries must not call this.
    pub async fn refresh_secondary_coordinator_pids(&self, tmux: &boss_tmux::Tmux) {
        self.inner.refresh_secondary_coordinator_pids(tmux).await;
    }

    /// Fixture-only forwarder of the production `stop_coordinator_instance` operation. Shipped
    /// binaries must not call this.
    pub async fn stop_coordinator_instance(
        &self,
        instance_id: &boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId,
    ) -> Result<()> {
        self.inner.stop_coordinator_instance(instance_id).await
    }

    /// Fixture-only forwarder of the production `coordinator_instance_for_pid` operation. Shipped
    /// binaries must not call this.
    pub fn coordinator_instance_for_pid(&self, pid: libc::pid_t) -> Option<String> {
        self.inner.coordinator_instance_for_pid(Some(pid))
    }

    /// Fixture-only forwarder of the production `coordinator_chat` operation. Shipped binaries must
    /// not call this.
    pub fn coordinator_chat(&self) -> Option<Arc<dyn boss_engine_coordinator_chat::ChatBackend>> {
        self.inner.coordinator_chat()
    }

    /// Fixture-only forwarder of the production `live_coordinator_chat_service` operation. Shipped
    /// binaries must not call this.
    pub fn live_coordinator_chat_service(&self) -> Option<boss_engine_coordinator_chat::ChatService> {
        self.inner.live_coordinator_chat_service()
    }

    /// Fixture-only forwarder of the production `install_coordinator_chat_service` operation.
    /// Shipped binaries must not call this.
    pub async fn install_coordinator_chat_service(
        &self,
        service: boss_engine_coordinator_chat::ChatService,
        lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) {
        ServerState::install_coordinator_chat_service(&self.inner, service, lifecycle_guard).await;
    }

    /// Fixture-only forwarder of the production `clear_coordinator_chat_service` operation. Shipped
    /// binaries must not call this.
    pub async fn clear_coordinator_chat_service(&self) {
        self.inner.clear_coordinator_chat_service().await;
    }

    /// Build the `ChatLaunchContext` the production launcher would use for the main coordinator,
    /// including any currently set test launch overrides.
    pub fn coordinator_chat_launch_context(
        &self,
        lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext {
        ServerState::coordinator_chat_launch_context(&self.inner, lifecycle_guard)
    }

    /// Build a production `CoordinatorSpawn` for `instance_id` and run its
    /// `ensure_session_directory` step, returning the rendered session directory path.
    pub fn ensure_coordinator_session_directory(
        &self,
        instance_id: &str,
        tmux: &boss_tmux::Tmux,
        lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> anyhow::Result<std::path::PathBuf> {
        let id = boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId::parse(instance_id)
            .map_err(|e| anyhow::anyhow!("invalid coordinator instance id: {e}"))?;
        self.inner
            .ensure_coordinator_session_directory_for_instance(&id, tmux, lifecycle_guard)
    }

    /// Fixture-only forwarder of the production `coordinator_has_draft` operation. Shipped binaries
    /// must not call this.
    pub fn coordinator_has_draft(&self) -> Option<bool> {
        self.inner.coordinator_has_draft()
    }

    /// Fixture-only forwarder of the production `conversation_redactor` operation. Shipped binaries
    /// must not call this.
    pub fn conversation_redactor(&self) -> Arc<dyn boss_engine_coordinator_chat::ConversationRedactor> {
        self.inner.conversation_redactor()
    }

    /// Replace the coordinator conversation redactor used by history import and live archival.
    pub fn set_conversation_redactor(&self, redactor: Arc<dyn boss_engine_coordinator_chat::ConversationRedactor>) {
        self.inner.set_conversation_redactor(redactor);
    }
}

/// Fixture-only forwarder of the production `handle_coordinator_chat` operation. Shipped binaries
/// must not call this.
pub async fn handle_coordinator_chat(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_chat::handle_coordinator_chat(ctx, req.try_into().expect("matching typed request")).await;
}

/// Fixture-only forwarder of the production `forward_chat_service_events` operation. Shipped
/// binaries must not call this.
pub async fn forward_chat_service_events(
    server: TestServer,
    service: boss_engine_coordinator_chat::ChatService,
    pushes: tokio::sync::broadcast::Receiver<boss_engine_coordinator_chat::ChatPush>,
    history_archiver: crate::app::coordinator_history::LiveHistoryArchiver,
) {
    crate::app::coordinator_chat::forward_chat_service_events(server.inner, service, pushes, history_archiver).await;
}

/// Fixture-only forwarder of the production `handle_subscribe` operation. Shipped binaries must not
/// call this.
pub async fn handle_subscribe(ctx: Dispatch, req: FrontendRequest) {
    crate::app::subscriptions::handle_subscribe(ctx, req.try_into().expect("matching typed request")).await;
}

/// Fixture-only forwarder of the production `handle_list_coordinator_guidance` operation. Shipped
/// binaries must not call this.
pub async fn handle_list_coordinator_guidance(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_guidance::handle_list_coordinator_guidance(
        ctx,
        req.try_into().expect("matching typed request"),
    )
    .await;
}

/// Fixture-only forwarder of the production `handle_get_coordinator_handoff` operation. Shipped
/// binaries must not call this.
pub async fn handle_get_coordinator_handoff(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_handoff::handle_get_coordinator_handoff(
        ctx,
        req.try_into().expect("matching typed request"),
    )
    .await;
}

/// Fixture-only forwarder of the production `handle_set_coordinator_handoff` operation. Shipped
/// binaries must not call this.
pub async fn handle_set_coordinator_handoff(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_handoff::handle_set_coordinator_handoff(
        ctx,
        req.try_into().expect("matching typed request"),
    )
    .await;
}

/// Fixture-only forwarder of the production `handle_verify_coordinator_reset_request` operation.
/// Shipped binaries must not call this.
pub async fn handle_verify_coordinator_reset_request(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_handoff::handle_verify_coordinator_reset_request(
        ctx,
        req.try_into().expect("matching typed request"),
    )
    .await;
}

/// Fixture-only forwarder of the production `deliver_authorization` operation. Shipped binaries
/// must not call this.
pub async fn deliver_authorization(
    server: TestServer,
    trigger: &'static str,
) -> boss_protocol::CoordinatorHandoffAuthorizationDelivery {
    crate::app::coordinator_handoff::deliver_authorization(server.inner, trigger).await
}

/// Fixture-only forwarder of the production `handle_recreate_coordinator` operation. Shipped
/// binaries must not call this.
pub async fn handle_recreate_coordinator(ctx: Dispatch, req: FrontendRequest) {
    crate::app::sessions::handle_recreate_coordinator(ctx, req.try_into().expect("matching typed request")).await;
}

/// Fixture-only forwarder of the production `handle_register_app_session` operation. Shipped
/// binaries must not call this.
pub async fn handle_register_app_session(ctx: Dispatch, req: FrontendRequest) {
    crate::app::sessions::handle_register_app_session(ctx, req.try_into().expect("matching typed request")).await;
}

/// Fixture-only forwarder of the production `attach_coordinator_to_registered_app` operation.
/// Shipped binaries must not call this.
pub async fn attach_coordinator_to_registered_app(server: TestServer) {
    crate::app::sessions::attach_coordinator_to_registered_app(server.inner).await;
}

/// Fixture-only forwarder of the production `refresh_coordinator_pid` operation. Shipped binaries
/// must not call this.
pub async fn refresh_coordinator_pid(
    server: &TestServer,
    tmux: &boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
) {
    crate::app::sessions::refresh_coordinator_pid(&server.inner, tmux, record).await;
}

/// Fixture-only forwarder of the production `maybe_rotate_coordinator_for_context_size_at`
/// operation. Shipped binaries must not call this.
pub fn maybe_rotate_coordinator_for_context_size_at(
    server: TestServer,
    tmux: boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    now_epoch_s: i64,
) -> Option<tokio::task::JoinHandle<()>> {
    crate::app::sessions::maybe_rotate_coordinator_for_context_size_at(server.inner, tmux, record, now_epoch_s)
}

/// Fixture-only forwarder of the production `handle_set_setting` operation. Shipped binaries must
/// not call this.
pub async fn handle_set_setting(ctx: Dispatch, req: FrontendRequest) {
    crate::app::engine_meta::handle_set_setting(ctx, req.try_into().expect("matching typed request")).await;
}

/// Fixture-only forwarder of the production `handle_get_coordinator_conversation` operation.
/// Shipped binaries must not call this.
pub async fn handle_get_coordinator_conversation(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_conversation::handle_get_coordinator_conversation(
        ctx,
        req.try_into().expect("matching typed request"),
    )
    .await;
}

/// Fixture-only forwarder of the production `handle_report_coordinator_draft_state` operation.
/// Shipped binaries must not call this.
pub async fn handle_report_coordinator_draft_state(ctx: Dispatch, req: FrontendRequest) {
    crate::app::coordinator_auto_upgrade::handle_report_coordinator_draft_state(
        ctx,
        req.try_into().expect("matching typed request"),
    )
    .await;
}

/// Fixture-only forwarder of the production `handle_read_ci_job_log` operation. Shipped binaries
/// must not call this.
pub async fn handle_read_ci_job_log(ctx: Dispatch, req: FrontendRequest) {
    crate::app::ci_jobs::handle_read_ci_job_log(ctx, req.try_into().expect("matching typed request")).await;
}

/// Fixture-only forwarder of the production `evaluate_idle_auto_upgrade_at` operation. Shipped
/// binaries must not call this.
pub async fn evaluate_idle_auto_upgrade_at(
    server: &TestServer,
    record: &boss_work_db::CoordinatorTmuxRecord,
    pending: &crate::app::coordinator_auto_upgrade::PendingCoordinatorUpgrade,
    now: Instant,
    threshold: Duration,
) -> bool {
    crate::app::coordinator_auto_upgrade::evaluate_idle_auto_upgrade_at(&server.inner, record, pending, now, threshold)
        .await
}

/// Fixture-only forwarder of the production `run_idle_auto_upgrade_if_due` operation. Shipped
/// binaries must not call this.
pub async fn run_idle_auto_upgrade_if_due(
    server: &TestServer,
    tmux: &boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    pending: &crate::app::coordinator_auto_upgrade::PendingCoordinatorUpgrade,
    now: Instant,
    threshold: Duration,
) -> bool {
    crate::app::coordinator_auto_upgrade::run_idle_auto_upgrade_if_due(
        &server.inner,
        tmux,
        record,
        pending,
        now,
        threshold,
    )
    .await
}

/// Fixture-only forwarder of the production `coordinator_chat_media_root` operation. Shipped
/// binaries must not call this.
pub fn coordinator_chat_media_root(server: &TestServer) -> Option<std::path::PathBuf> {
    crate::app::coordinator_history::coordinator_chat_media_root(&server.inner)
}

/// Fixture-only forwarder of the production `live_session_metadata` operation. Shipped binaries
/// must not call this.
pub fn live_session_metadata(server: &TestServer, generation_id: &str) -> boss_work_db::CoordinatorHistorySessionInput {
    crate::app::coordinator_history::live_session_metadata(&server.inner, generation_id)
}

/// Run one coordinator history import on this production server. When a slot's
/// `test_history_import_override` is set, those directories are scanned; otherwise sources resolve
/// from `CLAUDE_CONFIG_DIR` / `CODEX_HOME` and the coordinator session directory. `is_test_fixture:
/// true` skips host home scans.
pub async fn run_startup_history_import(
    server: &TestServer,
    is_test_fixture: bool,
) -> Result<crate::app::coordinator_history::HistoryImportReport> {
    crate::app::coordinator_history::run_startup_history_import(&server.inner, is_test_fixture).await
}

/// Fixture-only forwarder of the production `spawn_startup_history_import` operation. Shipped
/// binaries must not call this.
pub async fn spawn_startup_history_import(server: TestServer, is_test_fixture: bool) -> tokio::task::JoinHandle<()> {
    crate::app::coordinator_history::spawn_startup_history_import(server.inner, is_test_fixture).await
}

/// Fixture-only forwarder of the production `live_history_archiver` operation. Shipped binaries
/// must not call this.
pub fn live_history_archiver(
    server: &TestServer,
    generation_id: &str,
) -> (
    crate::app::coordinator_history::LiveHistoryArchiver,
    tokio::task::JoinHandle<()>,
) {
    crate::app::coordinator_history::LiveHistoryArchiver::new_for_instance(
        server.inner.clone(),
        boss_work_db::MAIN_COORDINATOR_INSTANCE_ID,
        generation_id,
    )
}

/// Fixture-only re-export of production `coordinator_chat` operations.
pub mod coordinator_chat {
    #[doc(inline)]
    pub use super::{forward_chat_service_events, handle_coordinator_chat};
}

/// Fixture-only re-export of production `coordinator_guidance` operations.
pub mod coordinator_guidance {
    #[doc(inline)]
    pub use super::handle_list_coordinator_guidance;
}

/// Fixture-only re-export of production `coordinator_handoff` operations.
pub mod coordinator_handoff {
    #[doc(inline)]
    pub use super::{
        deliver_authorization, handle_get_coordinator_handoff, handle_set_coordinator_handoff,
        handle_verify_coordinator_reset_request,
    };
    #[doc(inline)]
    pub use crate::app::coordinator_handoff::{
        PENDING_COALESCE_WINDOW, authorization_prompt, redact_inline_handoff_text, redact_rejected_caller_argv,
        rejected_caller_details,
    };
}

/// Fixture-only re-export of production `coordinator_history` operations.
pub mod coordinator_history {
    #[doc(inline)]
    pub use super::{
        coordinator_chat_media_root, live_history_archiver, live_session_metadata, run_startup_history_import,
        spawn_startup_history_import,
    };
    #[doc(inline)]
    pub use crate::app::coordinator_history::{
        COORDINATOR_CHAT_MEDIA_DIR_NAME, HistoryImportReport, HistoryImportSourceOverrides, HistoryImportSources,
        LiveHistoryArchiver, archive_live_items_blocking, import_sources_blocking,
    };
}

/// Fixture-only re-export of production `coordinator_auto_upgrade` operations.
pub mod coordinator_auto_upgrade {
    #[doc(inline)]
    pub use super::{
        evaluate_idle_auto_upgrade_at, handle_report_coordinator_draft_state, run_idle_auto_upgrade_if_due,
    };
    #[doc(inline)]
    pub use crate::app::coordinator_auto_upgrade::{
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, PendingCoordinatorUpgrade,
    };
}

/// Fixture-only re-export of production `coordinator_conversation` operations.
pub mod coordinator_conversation {
    #[doc(inline)]
    pub use super::handle_get_coordinator_conversation;
}

/// Fixture-only re-export of production `sessions` operations.
pub mod sessions {
    #[doc(inline)]
    pub use super::{
        attach_coordinator_to_registered_app, handle_recreate_coordinator, handle_register_app_session,
        maybe_rotate_coordinator_for_context_size_at, refresh_coordinator_pid,
    };
}

/// Fixture-only re-export of production `subscriptions` operations.
pub mod subscriptions {
    #[doc(inline)]
    pub use super::handle_subscribe;
}

/// Fixture-only re-export of production `ci_jobs` operations.
pub mod ci_jobs {
    #[doc(inline)]
    pub use super::handle_read_ci_job_log;
}
