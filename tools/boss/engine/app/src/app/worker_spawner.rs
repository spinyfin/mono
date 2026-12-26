use super::*;

#[async_trait]
impl boss_engine_runtime::spawn_flow::WorkerSpawner for ServerState {
    async fn send_to_app_request(
        &self,
        request: EngineToAppRequest,
        timeout: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        // Ghostty surface allocation must stay serialized even though the
        // worker processes are already running independently in tmux.
        if let EngineToAppRequest::AttachWorkerPane(input) = request {
            return self.attach_worker_viewer(input, timeout).await;
        }
        self.send_to_app(request, timeout).await
    }

    async fn abort_worker_spawn(&self, run_id: &str) -> Result<(), String> {
        // Close any attached ACP controller before reaping the tmux process so
        // an aborted spawn never leaks a live controller or client socket.
        self.close_acp_worker_session(run_id).await;
        // The rejected slot belongs to another viewer. Reap only our tmux
        // process; release_worker_pane would also detach by slot.
        let outcome = self.reap_tmux_worker(run_id).await;
        self.agent_jsonl_progress_manager.stop_run(run_id);
        if outcome != tmux_teardown::TmuxTeardownOutcome::Reaped {
            return Err("token-verified tmux teardown refused; retaining workspace for recovery".into());
        }
        // The process is gone and this path never reaches `release_worker_pane`,
        // so drop its pid entry here rather than leave it resolvable.
        self.worker_registry.forget_run_pids(run_id);
        Ok(())
    }

    fn worker_registry(&self) -> &WorkerRegistry {
        &self.worker_registry
    }

    fn work_db(&self) -> Option<&WorkDb> {
        Some(&self.work_db)
    }

    fn design_docs(&self) -> Option<Arc<boss_engine_design_docs::DesignDocsService>> {
        Some(self.design_docs.clone())
    }

    async fn reap_worker_pane(&self, run_id: &str) {
        // Delegate to the inherent reaper, discarding the outcome — the
        // spawn-completion path already knows the worker came up (it just
        // returned a pid); it calls this purely to kill it.
        let _ = ServerState::release_worker_pane(self, run_id).await;
    }

    fn live_worker_state_registry(&self) -> Option<&LiveWorkerStateRegistry> {
        Some(&self.live_worker_states)
    }

    async fn publish_live_worker_states(&self) {
        self.broadcast_live_worker_states().await;
    }

    async fn note_worker_viewer_attach_failed(&self, run_id: &str) {
        tracing::info!(
            run_id,
            "spawn-time viewer attach failed; scheduling the bounded worker pane re-attach"
        );
        // Give a newly spawned worker a fresh retry budget.
        self.pane.viewer_reattach_retry_attempt.store(0, Ordering::Relaxed);
        self.schedule_worker_viewer_reattach_retry().await;
    }

    fn start_live_status_slot(&self, slot_id: u8, run_id: &str, driver: Arc<dyn AgentDriver>) {
        let Some(arc_self) = self._self_weak.upgrade() else {
            tracing::debug!(slot_id, "start_live_status_slot: ServerState already dropped",);
            return;
        };
        // Hand the slot the engine's utility-model provider rather than a
        // bare key: the provider owns endpoint, model and credential together,
        // and is resolved once at startup for the same reason the key used to
        // be snapshotted here — none of it changes for the worker's lifetime.
        let utility = arc_self.utility_model.clone();
        let broadcaster: Arc<dyn LiveStatusBroadcaster> = arc_self.clone();
        let resolver: Arc<dyn TranscriptPathResolver> = arc_self.clone();
        self.live_status_manager.start_slot(
            slot_id,
            LiveStatusRun::new(run_id, driver),
            utility,
            self.live_worker_states.clone(),
            broadcaster,
            resolver,
        );
    }

    fn prepare_progress_ingress(
        &self,
        run_id: &str,
        driver: Arc<dyn AgentDriver>,
        ingress: boss_engine_driver::ProgressIngress,
    ) -> Result<(), String> {
        let boss_engine_driver::ProgressIngress::AgentJsonlFile(ingress) = ingress else {
            // Recorded, not skipped. Readoption reads this row to decide what
            // to re-establish, and "no row" has to keep meaning "no engine
            // ever armed an ingress here" rather than doubling as "this
            // driver doesn't tail a file".
            if let Err(err) = self.work_db.store_ingress_checkpoint(
                run_id,
                &boss_engine_runtime::agent_jsonl_progress::IngressCheckpoint::NotFileIngress,
            ) {
                tracing::warn!(
                    run_id,
                    %err,
                    "progress ingress: could not record that this run has no file ingress",
                );
            }
            return Ok(());
        };
        let Some(arc_self) = self._self_weak.upgrade() else {
            return Err("ServerState already dropped".to_owned());
        };
        self.agent_jsonl_progress_manager.prepare_run(
            run_id,
            driver,
            ingress,
            worker_events::ServerEventSink(arc_self),
            self.work_db.clone(),
        )
    }

    fn activate_progress_ingress(&self, run_id: &str) {
        self.agent_jsonl_progress_manager.activate_run(run_id);
        self.start_native_control_watch(run_id);
    }

    fn stop_progress_ingress(&self, run_id: &str) {
        self.agent_jsonl_progress_manager.stop_run(run_id);
    }

    async fn reestablish_progress_ingress(
        &self,
        execution: &boss_work_db::WorkExecution,
        driver: Option<Arc<dyn AgentDriver>>,
    ) -> boss_engine_runtime::spawn_flow::IngressReadoption {
        self.readopt_progress_ingress(execution, driver).await
    }

    async fn start_acp_worker(
        &self,
        run_id: &str,
        launch: boss_engine_driver::AcpWorkerLaunch,
        initial_prompt: String,
    ) -> Result<(), String> {
        self.start_acp_worker_session(run_id, launch, initial_prompt).await
    }

    fn draft_pr_mode(&self) -> bool {
        self.settings.is_enabled("default_pr_draft_mode")
    }

    fn non_opus_auto_mode(&self) -> bool {
        self.settings.is_enabled("workers.non_opus_permission_mode")
    }

    fn agent_bazel_config_enabled(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::AGENT_BAZEL_CONFIG_FLAG)
    }
}
