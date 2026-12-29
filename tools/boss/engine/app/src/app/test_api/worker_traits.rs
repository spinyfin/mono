//! Preserve the real worker service traits at the opaque fixture boundary.
//!
//! Each impl forwards to the production `ServerState` trait implementation so
//! independent suites can drive spawn, husk sweep, pane release, and related
//! seams without naming the private server type.

use super::TestServer;
use crate::app::*;

/// Production [`WorkerSpawner`] on the opaque [`TestServer`] facade.
#[async_trait::async_trait]
impl boss_engine_runtime::spawn_flow::WorkerSpawner for TestServer {
    async fn send_to_app_request(
        &self,
        request: EngineToAppRequest,
        timeout: Duration,
    ) -> Result<EngineToAppResponse, SendToAppError> {
        boss_engine_runtime::spawn_flow::WorkerSpawner::send_to_app_request(self.inner.as_ref(), request, timeout).await
    }

    async fn abort_worker_spawn(&self, run_id: &str) -> Result<(), String> {
        boss_engine_runtime::spawn_flow::WorkerSpawner::abort_worker_spawn(self.inner.as_ref(), run_id).await
    }

    fn worker_registry(&self) -> &WorkerRegistry {
        boss_engine_runtime::spawn_flow::WorkerSpawner::worker_registry(self.inner.as_ref())
    }

    fn work_db(&self) -> Option<&WorkDb> {
        boss_engine_runtime::spawn_flow::WorkerSpawner::work_db(self.inner.as_ref())
    }

    fn design_docs(&self) -> Option<Arc<boss_engine_design_docs::DesignDocsService>> {
        boss_engine_runtime::spawn_flow::WorkerSpawner::design_docs(self.inner.as_ref())
    }

    async fn reap_worker_pane(&self, run_id: &str) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::reap_worker_pane(self.inner.as_ref(), run_id).await
    }

    fn live_worker_state_registry(&self) -> Option<&LiveWorkerStateRegistry> {
        boss_engine_runtime::spawn_flow::WorkerSpawner::live_worker_state_registry(self.inner.as_ref())
    }

    async fn publish_live_worker_states(&self) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::publish_live_worker_states(self.inner.as_ref()).await
    }

    async fn note_worker_viewer_attach_failed(&self, run_id: &str) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::note_worker_viewer_attach_failed(self.inner.as_ref(), run_id)
            .await
    }

    fn start_live_status_slot(&self, slot_id: u8, run_id: &str, driver: Arc<dyn AgentDriver>) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::start_live_status_slot(
            self.inner.as_ref(),
            slot_id,
            run_id,
            driver,
        )
    }

    fn prepare_progress_ingress(
        &self,
        run_id: &str,
        driver: Arc<dyn AgentDriver>,
        ingress: boss_engine_driver::ProgressIngress,
    ) -> Result<(), String> {
        boss_engine_runtime::spawn_flow::WorkerSpawner::prepare_progress_ingress(
            self.inner.as_ref(),
            run_id,
            driver,
            ingress,
        )
    }

    fn activate_progress_ingress(&self, run_id: &str) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::activate_progress_ingress(self.inner.as_ref(), run_id)
    }

    fn stop_progress_ingress(&self, run_id: &str) {
        boss_engine_runtime::spawn_flow::WorkerSpawner::stop_progress_ingress(self.inner.as_ref(), run_id)
    }

    async fn reestablish_progress_ingress(
        &self,
        execution: &boss_work_db::WorkExecution,
        driver: Option<Arc<dyn AgentDriver>>,
    ) -> boss_engine_runtime::spawn_flow::IngressReadoption {
        boss_engine_runtime::spawn_flow::WorkerSpawner::reestablish_progress_ingress(
            self.inner.as_ref(),
            execution,
            driver,
        )
        .await
    }

    async fn start_acp_worker(
        &self,
        run_id: &str,
        launch: boss_engine_driver::AcpWorkerLaunch,
        initial_prompt: String,
    ) -> Result<(), String> {
        boss_engine_runtime::spawn_flow::WorkerSpawner::start_acp_worker(
            self.inner.as_ref(),
            run_id,
            launch,
            initial_prompt,
        )
        .await
    }

    fn draft_pr_mode(&self) -> bool {
        boss_engine_runtime::spawn_flow::WorkerSpawner::draft_pr_mode(self.inner.as_ref())
    }

    fn non_opus_auto_mode(&self) -> bool {
        boss_engine_runtime::spawn_flow::WorkerSpawner::non_opus_auto_mode(self.inner.as_ref())
    }

    fn agent_bazel_config_enabled(&self) -> bool {
        boss_engine_runtime::spawn_flow::WorkerSpawner::agent_bazel_config_enabled(self.inner.as_ref())
    }
}

#[async_trait::async_trait]
/// Production [`TransientRecoveryReaper`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::transient_recovery::TransientRecoveryReaper for TestServer {
    async fn reap_worker(&self, execution_id: &str) -> PaneReleaseOutcome {
        boss_engine_runtime::transient_recovery::TransientRecoveryReaper::reap_worker(self.inner.as_ref(), execution_id)
            .await
    }
}

#[async_trait::async_trait]
/// Production [`WorkerNudger`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::transient_recovery::WorkerNudger for TestServer {
    async fn nudge_worker(&self, run_id: &str, text: String) -> Result<(), String> {
        boss_engine_runtime::transient_recovery::WorkerNudger::nudge_worker(self.inner.as_ref(), run_id, text).await
    }

    fn verified_kiro_resume_enabled(&self) -> bool {
        boss_engine_runtime::transient_recovery::WorkerNudger::verified_kiro_resume_enabled(self.inner.as_ref())
    }

    async fn resume_failed_turn_worker(
        &self,
        run_id: &str,
        text: String,
        skip_interrupt: bool,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
            self.inner.as_ref(),
            run_id,
            text,
            skip_interrupt,
        )
        .await
    }

    async fn settle_failed_turn_worker(&self, run_id: &str) -> Result<(), String> {
        boss_engine_runtime::transient_recovery::WorkerNudger::settle_failed_turn_worker(self.inner.as_ref(), run_id)
            .await
    }

    async fn resume_throttled_turn_worker(
        &self,
        run_id: &str,
        text: String,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        boss_engine_runtime::transient_recovery::WorkerNudger::resume_throttled_turn_worker(
            self.inner.as_ref(),
            run_id,
            text,
        )
        .await
    }

    fn feature_enabled(&self, flag: &str) -> bool {
        boss_engine_runtime::transient_recovery::WorkerNudger::feature_enabled(self.inner.as_ref(), flag)
    }

    async fn interrupt_credit_worker(&self, run_id: &str) -> Result<(), String> {
        boss_engine_runtime::transient_recovery::WorkerNudger::interrupt_credit_worker(self.inner.as_ref(), run_id)
            .await
    }

    async fn capture_worker(&self, run_id: &str) -> Result<String, String> {
        boss_engine_runtime::transient_recovery::WorkerNudger::capture_worker(self.inner.as_ref(), run_id).await
    }

    async fn broadcast_live_states(&self) {
        boss_engine_runtime::transient_recovery::WorkerNudger::broadcast_live_states(self.inner.as_ref()).await
    }
}

#[async_trait::async_trait]
/// Production [`SpawnAckReaper`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper for TestServer {
    async fn resubmit_prompt(&self, execution_id: &str) -> anyhow::Result<()> {
        boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper::resubmit_prompt(self.inner.as_ref(), execution_id).await
    }

    async fn reap_worker(&self, execution_id: &str) {
        boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper::reap_worker(self.inner.as_ref(), execution_id).await
    }
}

#[async_trait::async_trait]
/// Production [`WorkerViewerDetach`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach for TestServer {
    async fn confirm_process_torn_down(&self, execution_id: &str) -> Result<(), String> {
        boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach::confirm_process_torn_down(
            self.inner.as_ref(),
            execution_id,
        )
        .await
    }

    async fn confirm_viewers_detached(&self, run_ids: &[String]) -> Vec<Result<(), String>> {
        boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach::confirm_viewers_detached(
            self.inner.as_ref(),
            run_ids,
        )
        .await
    }
}

#[async_trait::async_trait]
/// Production [`HuskPaneSweepSource`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource for TestServer {
    async fn list_husk_candidates(&self) -> Option<Vec<boss_engine_runtime::tmux_adoption::UntrackedTmuxSession>> {
        boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource::list_husk_candidates(self.inner.as_ref()).await
    }

    fn tmux_operator_prefix(&self) -> String {
        boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource::tmux_operator_prefix(self.inner.as_ref())
    }

    async fn retire_husk(&self, session: &boss_engine_runtime::tmux_adoption::UntrackedTmuxSession) {
        boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource::retire_husk(self.inner.as_ref(), session).await
    }
}

#[async_trait::async_trait]
/// Production [`LiveWorkerConvergence`] on the opaque [`TestServer`] facade.
impl boss_engine_runtime::worker_readoption::LiveWorkerConvergence for TestServer {
    async fn converge_live_worker(&self, execution_id: &str, trigger: &str) {
        boss_engine_runtime::worker_readoption::LiveWorkerConvergence::converge_live_worker(
            self.inner.as_ref(),
            execution_id,
            trigger,
        )
        .await
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl boss_engine_app_test_support::worker_fixture::WorkerFixture for ServerState {
    fn work_db(&self) -> &Arc<WorkDb> {
        &self.work_db
    }
    fn register_worker(&self, pid: libc::pid_t, run: String) {
        self.worker_registry.register(pid, run);
    }
    fn register_run_slot(&self, run: &str, slot: u8) {
        self.worker_registry.register_run_slot(run, slot);
    }
    fn register_tmux_run_slot(&self, run: &str, slot: u8, session: &str) {
        self.worker_registry.register_tmux_run_slot(run, slot, session);
    }
    fn register_spawn(&self, slot: u8, run: String, model: &str, pid: i32) {
        self.live_worker_states.register_spawn(slot, run, model, pid, None);
    }
    fn set_worker_activity(&self, slot: u8, activity: boss_protocol::WorkerActivity) {
        self.live_worker_states.set_activity_for_test(slot, activity);
    }
    fn worker_activity(&self, slot: u8) -> Option<boss_protocol::WorkerActivity> {
        self.live_worker_states.get(slot).map(|state| state.activity)
    }
    fn apply_worker_event(&self, slot: u8, event: &boss_protocol::WorkerEvent) {
        self.live_worker_states.apply_event(slot, event);
    }
    fn worker_event_sender(&self) -> boss_engine_app_test_support::worker_fixture::WorkerEventSender {
        let registry = self.live_worker_states.clone();
        Arc::new(move |slot, event| {
            registry.apply_event(slot, &event);
        })
    }
    fn preserve_workspace(&self, execution: &str) {
        boss_engine_runtime::test_support::preserve_test_workspace(&self.work_db, execution);
    }

    fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux) {
        self.set_tmux_override_for_test(tmux);
    }
    fn set_delivery_tmux(&self, tmux: boss_tmux::Tmux) {
        *self.pane.delivery_tmux_override.write().unwrap() = Some(tmux);
    }
    async fn deliver_app_response(&self, session: &str, request: &str, response: EngineToAppResponse) {
        self.deliver_app_response(session, request, response).await;
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl boss_engine_app_test_support::worker_fixture::WorkerFixture for TestServer {
    fn work_db(&self) -> &Arc<WorkDb> {
        &self.work_db
    }
    fn register_worker(&self, pid: libc::pid_t, run: String) {
        self.worker_registry.register(pid, run);
    }
    fn register_run_slot(&self, run: &str, slot: u8) {
        self.worker_registry.register_run_slot(run, slot);
    }
    fn register_tmux_run_slot(&self, run: &str, slot: u8, session: &str) {
        self.worker_registry.register_tmux_run_slot(run, slot, session);
    }
    fn register_spawn(&self, slot: u8, run: String, model: &str, pid: i32) {
        self.live_worker_states.register_spawn(slot, run, model, pid, None);
    }
    fn set_worker_activity(&self, slot: u8, activity: boss_protocol::WorkerActivity) {
        self.live_worker_states.set_activity_for_test(slot, activity);
    }
    fn worker_activity(&self, slot: u8) -> Option<boss_protocol::WorkerActivity> {
        self.live_worker_states.get(slot).map(|state| state.activity)
    }
    fn apply_worker_event(&self, slot: u8, event: &boss_protocol::WorkerEvent) {
        self.live_worker_states.apply_event(slot, event);
    }
    fn worker_event_sender(&self) -> boss_engine_app_test_support::worker_fixture::WorkerEventSender {
        let registry = self.live_worker_states.clone();
        Arc::new(move |slot, event| {
            registry.apply_event(slot, &event);
        })
    }
    fn preserve_workspace(&self, execution: &str) {
        boss_engine_runtime::test_support::preserve_test_workspace(&self.work_db, execution);
    }

    fn set_tmux_override_for_test(&self, tmux: boss_tmux::Tmux) {
        self.set_tmux_override_for_test(tmux);
    }
    fn set_delivery_tmux(&self, tmux: boss_tmux::Tmux) {
        *self.delivery_tmux_override().write().unwrap() = Some(tmux);
    }
    async fn deliver_app_response(&self, session: &str, request: &str, response: EngineToAppResponse) {
        self.deliver_app_response(session, request, response).await;
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl boss_engine_app_test_support::worker_fixture::ProbeFixture for TestServer {
    fn clone_probe_fixture(&self) -> Arc<dyn boss_engine_app_test_support::worker_fixture::ProbeFixture> {
        Arc::new(self.clone())
    }
    async fn dispatch_live_worker_state(&self, event: boss_protocol::WorkerEvent, run: Option<String>) {
        let incoming = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(event, run, None);
        super::worker_routes::worker_events::dispatch_live_worker_state(self, &incoming).await;
    }
    fn probe_lifecycle_state(&self, probe_id: &str) -> Option<boss_protocol::ProbeDeliveryState> {
        self.probe_lifecycle_state(probe_id)
    }
    fn probe_record_debug(&self, probe_id: &str) -> String {
        format!("{:?}", self.worker_probe_record(probe_id))
    }
}
