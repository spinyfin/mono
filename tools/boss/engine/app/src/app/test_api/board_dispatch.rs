//! Test-only access to board state and production publication services.
use super::*;

pub use super::super::pane_ops::RevealItemError;
pub fn work_item_needs_dispatch(db: &WorkDb, id: &str) -> bool {
    super::super::handler_helpers::work_item_needs_dispatch(db, id)
}

impl TestServer {
    pub fn restore_dispatch_focus(&self) {
        super::super::dispatch_focus::restore_persisted_dispatch_focus(&self.inner);
    }

    #[cfg(test)]
    pub fn try_from_config(cfg: Arc<RuntimeConfig>) -> Result<Self> {
        let inner = ServerState::new_arc_with_credentials(
            cfg,
            None,
            None,
            ServerStateOverrides::default(),
            test_credentials(),
        )?;
        Ok(super::wrap_state(inner))
    }

    pub fn queued_dispatch(&self) -> std::collections::BTreeMap<String, boss_protocol::QueuedDispatch> {
        self.inner.published_queued_dispatch.lock().unwrap().clone()
    }

    pub fn bump_work_revision(&self) -> u64 {
        self.inner.bump_work_revision()
    }
    pub fn spawn_pause_state_health_broadcaster(&self) -> tokio::task::JoinHandle<()> {
        self.inner.spawn_pause_state_health_broadcaster()
    }
    pub fn spawn_spawn_streak_health_broadcaster(&self) -> tokio::task::JoinHandle<()> {
        self.inner.spawn_spawn_streak_health_broadcaster()
    }
    pub async fn record_selected_product(&self, session_id: &str, product_id: Option<String>) -> bool {
        self.inner.record_selected_product(session_id, product_id).await
    }
    pub async fn resolve_work_item_id(&self, id: &str) -> Result<String> {
        self.inner.resolve_work_item_id(id).await
    }
    pub async fn resolve_work_item_id_including_deleted(&self, id: &str) -> Result<String> {
        self.inner.resolve_work_item_id_including_deleted(id).await
    }
    pub async fn resolve_work_item_id_with_db(&self, db: &WorkDb, id: &str) -> Result<String> {
        self.inner.resolve_work_item_id_with_db(db, id).await
    }
    pub async fn reveal_work_item(&self, id: &str) -> Result<String, RevealItemError> {
        self.inner.reveal_work_item(id).await
    }
}

#[cfg(test)]
pub fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(boss_engine_app_test_support::server_services::with_pr_state_checker(checker).into())
}

pub fn restore_persisted_dispatch_pause(db: &WorkDb, coordinator: &ExecutionCoordinator) -> bool {
    super::super::handler_helpers::restore_persisted_dispatch_pause(db, coordinator)
}

#[cfg(test)]
pub use boss_engine_app_test_support::worker_helpers::register_idle_worker_handles;
