//! Preserve the real worker service traits at the opaque fixture boundary.
//!
//! Each impl forwards to the production `ServerState` trait implementation so
//! independent suites can drive spawn, husk sweep, pane release, and related
//! seams without naming the private server type.

use super::TestServer;
#[cfg(test)]
use crate::app::*;

/// Forward the engine runtime traits implemented by `ServerState` through an
/// opaque `TestServer` wrapper. Both `app::test_api::TestServer` and
/// `boss_engine_app_fixtures::TestServer` invoke this macro so every trait
/// method list lives in one place and defaulted methods cannot silently drift.
#[cfg(any(test, feature = "test-support"))]
#[macro_export]
macro_rules! forward_test_server_runtime_traits {
    ($target:ty, $self:ident => $delegate:expr) => {
        /// Production `TranscriptPathResolver` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::live_status_loop::TranscriptPathResolver for $target {
            async fn transcript_path(&self, run_id: &str) -> ::std::option::Option<::std::path::PathBuf> {
                let $self = self;
                boss_engine_runtime::live_status_loop::TranscriptPathResolver::transcript_path($delegate, run_id).await
            }

            async fn transcript_read_limit(
                &self,
                path: &::std::path::Path,
            ) -> ::std::result::Result<u64, ::std::string::String> {
                let $self = self;
                boss_engine_runtime::live_status_loop::TranscriptPathResolver::transcript_read_limit($delegate, path)
                    .await
            }

            async fn worker_can_refresh(
                &self,
                run_id: &str,
            ) -> boss_engine_runtime::worker_refresh_liveness::WorkerRefreshPermit {
                let $self = self;
                boss_engine_runtime::live_status_loop::TranscriptPathResolver::worker_can_refresh($delegate, run_id)
                    .await
            }

            async fn transcript_containment_root(&self, run_id: &str) -> ::std::option::Option<::std::path::PathBuf> {
                let $self = self;
                boss_engine_runtime::live_status_loop::TranscriptPathResolver::transcript_containment_root(
                    $delegate, run_id,
                )
                .await
            }
        }

        /// Production `WorkerReaper` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::terminal_work_sweep::WorkerReaper for $target {
            async fn reap_terminal_worker(&self, run_id: &str) {
                let $self = self;
                boss_engine_runtime::terminal_work_sweep::WorkerReaper::reap_terminal_worker($delegate, run_id).await;
            }
        }

        /// Production `StaleWorkerReaper` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper for $target {
            fn record_worker_stop(&self) -> bool {
                let $self = self;
                boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper::record_worker_stop($delegate)
            }

            async fn reap_worker(&self, execution_id: &str) {
                let $self = self;
                boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper::reap_worker($delegate, execution_id).await;
            }

            async fn reap_worker_with_outcome(
                &self,
                execution_id: &str,
            ) -> boss_engine_runtime::stale_worker_sweep::StaleReapCleanupOutcome {
                let $self = self;
                boss_engine_runtime::stale_worker_sweep::StaleWorkerReaper::reap_worker_with_outcome(
                    $delegate,
                    execution_id,
                )
                .await
            }
        }

        /// Production `WorkerSpawner` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::spawn_flow::WorkerSpawner for $target {
            async fn send_to_app_request(
                &self,
                request: boss_protocol::EngineToAppRequest,
                timeout: ::std::time::Duration,
            ) -> ::std::result::Result<boss_protocol::EngineToAppResponse, $crate::app::test_api::SendToAppError> {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::send_to_app_request($delegate, request, timeout).await
            }

            async fn abort_worker_spawn(&self, run_id: &str) -> ::std::result::Result<(), ::std::string::String> {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::abort_worker_spawn($delegate, run_id).await
            }

            fn worker_registry(&self) -> &boss_engine_runtime::worker_registry::WorkerRegistry {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::worker_registry($delegate)
            }

            fn work_db(&self) -> ::std::option::Option<&boss_work_db::WorkDb> {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::work_db($delegate)
            }

            fn design_docs(&self) -> ::std::option::Option<::std::sync::Arc<$crate::app::test_api::DesignDocsService>> {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::design_docs($delegate)
            }

            async fn reap_worker_pane(&self, run_id: &str) {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::reap_worker_pane($delegate, run_id).await
            }

            fn live_worker_state_registry(
                &self,
            ) -> ::std::option::Option<&boss_engine_live_worker_state::LiveWorkerStateRegistry> {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::live_worker_state_registry($delegate)
            }

            async fn publish_live_worker_states(&self) {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::publish_live_worker_states($delegate).await
            }

            async fn note_worker_viewer_attach_failed(&self, run_id: &str) {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::note_worker_viewer_attach_failed($delegate, run_id)
                    .await
            }

            fn start_live_status_slot(
                &self,
                slot_id: u8,
                run_id: &str,
                driver: ::std::sync::Arc<dyn boss_engine_driver::AgentDriver>,
            ) {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::start_live_status_slot(
                    $delegate, slot_id, run_id, driver,
                )
            }

            fn prepare_progress_ingress(
                &self,
                run_id: &str,
                driver: ::std::sync::Arc<dyn boss_engine_driver::AgentDriver>,
                ingress: boss_engine_driver::ProgressIngress,
            ) -> ::std::result::Result<(), ::std::string::String> {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::prepare_progress_ingress(
                    $delegate, run_id, driver, ingress,
                )
            }

            fn activate_progress_ingress(&self, run_id: &str) {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::activate_progress_ingress($delegate, run_id)
            }

            fn stop_progress_ingress(&self, run_id: &str) {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::stop_progress_ingress($delegate, run_id)
            }

            async fn reestablish_progress_ingress(
                &self,
                execution: &boss_work_db::WorkExecution,
                driver: ::std::option::Option<::std::sync::Arc<dyn boss_engine_driver::AgentDriver>>,
            ) -> boss_engine_runtime::spawn_flow::IngressReadoption {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::reestablish_progress_ingress(
                    $delegate, execution, driver,
                )
                .await
            }

            async fn start_acp_worker(
                &self,
                run_id: &str,
                launch: boss_engine_driver::AcpWorkerLaunch,
                initial_prompt: ::std::string::String,
            ) -> ::std::result::Result<(), ::std::string::String> {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::start_acp_worker(
                    $delegate,
                    run_id,
                    launch,
                    initial_prompt,
                )
                .await
            }

            fn draft_pr_mode(&self) -> bool {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::draft_pr_mode($delegate)
            }

            fn non_opus_auto_mode(&self) -> bool {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::non_opus_auto_mode($delegate)
            }

            fn agent_bazel_config_enabled(&self) -> bool {
                let $self = self;
                boss_engine_runtime::spawn_flow::WorkerSpawner::agent_bazel_config_enabled($delegate)
            }
        }

        /// Production `TransientRecoveryReaper` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::transient_recovery::TransientRecoveryReaper for $target {
            async fn reap_worker(&self, execution_id: &str) -> boss_engine_completion::PaneReleaseOutcome {
                let $self = self;
                boss_engine_runtime::transient_recovery::TransientRecoveryReaper::reap_worker($delegate, execution_id)
                    .await
            }
        }

        /// Production `WorkerNudger` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::transient_recovery::WorkerNudger for $target {
            async fn nudge_worker(
                &self,
                run_id: &str,
                text: ::std::string::String,
            ) -> ::std::result::Result<(), ::std::string::String> {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::nudge_worker($delegate, run_id, text).await
            }

            fn verified_kiro_resume_enabled(&self) -> bool {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::verified_kiro_resume_enabled($delegate)
            }

            async fn resume_failed_turn_worker(
                &self,
                run_id: &str,
                text: ::std::string::String,
                skip_interrupt: bool,
            ) -> ::std::result::Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::resume_failed_turn_worker(
                    $delegate,
                    run_id,
                    text,
                    skip_interrupt,
                )
                .await
            }

            async fn settle_failed_turn_worker(
                &self,
                run_id: &str,
            ) -> ::std::result::Result<(), ::std::string::String> {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::settle_failed_turn_worker($delegate, run_id)
                    .await
            }

            async fn resume_throttled_turn_worker(
                &self,
                run_id: &str,
                text: ::std::string::String,
            ) -> ::std::result::Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::resume_throttled_turn_worker(
                    $delegate, run_id, text,
                )
                .await
            }

            fn feature_enabled(&self, flag: &str) -> bool {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::feature_enabled($delegate, flag)
            }

            async fn interrupt_credit_worker(&self, run_id: &str) -> ::std::result::Result<(), ::std::string::String> {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::interrupt_credit_worker($delegate, run_id).await
            }

            async fn capture_worker(
                &self,
                run_id: &str,
            ) -> ::std::result::Result<::std::string::String, ::std::string::String> {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::capture_worker($delegate, run_id).await
            }

            async fn broadcast_live_states(&self) {
                let $self = self;
                boss_engine_runtime::transient_recovery::WorkerNudger::broadcast_live_states($delegate).await
            }
        }

        /// Production `SpawnAckReaper` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper for $target {
            async fn resubmit_prompt(&self, execution_id: &str) -> anyhow::Result<()> {
                let $self = self;
                boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper::resubmit_prompt($delegate, execution_id).await
            }

            async fn reap_worker(&self, execution_id: &str) {
                let $self = self;
                boss_engine_runtime::spawn_ack_sweep::SpawnAckReaper::reap_worker($delegate, execution_id).await
            }
        }

        /// Production `WorkerViewerDetach` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach for $target {
            async fn confirm_process_torn_down(
                &self,
                execution_id: &str,
            ) -> ::std::result::Result<(), ::std::string::String> {
                let $self = self;
                boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach::confirm_process_torn_down(
                    $delegate,
                    execution_id,
                )
                .await
            }

            async fn confirm_viewers_detached(
                &self,
                run_ids: &[::std::string::String],
            ) -> ::std::vec::Vec<::std::result::Result<(), ::std::string::String>> {
                let $self = self;
                boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach::confirm_viewers_detached($delegate, run_ids)
                    .await
            }
        }

        /// Production `HuskPaneSweepSource` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource for $target {
            async fn list_husk_candidates(
                &self,
            ) -> ::std::option::Option<::std::vec::Vec<boss_engine_runtime::tmux_adoption::UntrackedTmuxSession>> {
                let $self = self;
                boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource::list_husk_candidates($delegate).await
            }

            fn tmux_operator_prefix(&self) -> ::std::string::String {
                let $self = self;
                boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource::tmux_operator_prefix($delegate)
            }

            async fn retire_husk(&self, session: &boss_engine_runtime::tmux_adoption::UntrackedTmuxSession) {
                let $self = self;
                boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource::retire_husk($delegate, session).await
            }
        }

        /// Production `LiveWorkerConvergence` on the opaque fixture facade.
        #[async_trait::async_trait]
        impl boss_engine_runtime::worker_readoption::LiveWorkerConvergence for $target {
            async fn converge_live_worker(&self, execution_id: &str, trigger: &str) {
                let $self = self;
                boss_engine_runtime::worker_readoption::LiveWorkerConvergence::converge_live_worker(
                    $delegate,
                    execution_id,
                    trigger,
                )
                .await
            }
        }
    };
}

crate::forward_test_server_runtime_traits!(TestServer, this => this.inner.as_ref());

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
