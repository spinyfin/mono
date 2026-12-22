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

    pub fn from_config(cfg: Arc<RuntimeConfig>) -> Result<Self> {
        let inner = ServerState::new_arc_with_credentials(
            cfg,
            None,
            None,
            ServerStateOverrides::default(),
            test_credentials(),
        )?;
        Ok(super::wrap(inner))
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
    pub async fn selected_product_state(&self) -> boss_protocol::SelectedProductState {
        self.inner.selected_product_state().await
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

pub fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (TestServer, tempfile::TempDir) {
    TestServer::with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        pr_state_checker: Some(checker),
        ..Default::default()
    })
}

pub fn restore_persisted_dispatch_pause(db: &WorkDb, coordinator: &ExecutionCoordinator) -> bool {
    super::super::handler_helpers::restore_persisted_dispatch_pause(db, coordinator)
}

pub fn register_idle_worker(server: &TestServer, run_id: &str, slot_id: u8) {
    register_idle_worker_handles(&server.worker_registry, &server.live_worker_states, run_id, slot_id);
}

pub fn register_idle_worker_handles(
    worker_registry: &boss_engine_runtime::worker_registry::WorkerRegistry,
    live_worker_states: &LiveWorkerStateRegistry,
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
