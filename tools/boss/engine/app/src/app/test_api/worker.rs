//! Test-only forwarding to the production server.

use super::TestServer;
use crate::app::pane_ops::{FocusPaneError, OpenDocumentError, SendInputError};
use crate::app::readoption::IngressReadoption;
use crate::app::tmux_teardown::TmuxTeardownOutcome;
use crate::app::*;
use boss_engine_runtime::husk_pane_sweep::HuskPaneSweepSource;
use boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach;
use boss_engine_runtime::spawn_flow::WorkerSpawner;
use boss_engine_runtime::transient_recovery::ResumeTurnError;
use boss_engine_runtime::transient_recovery::WorkerNudger;
use boss_protocol::WorkExecution;
use boss_tmux::Tmux;
use boss_work_db::TmuxIdentity;

impl TestServer {
    pub async fn abort_worker_spawn(&self, run_id: &str) -> Result<(), String> {
        self.inner.abort_worker_spawn(run_id).await
    }

    pub fn tmux_for_run(&self, socket_tmux: &boss_tmux::Tmux, server_label: &str) -> anyhow::Result<boss_tmux::Tmux> {
        self.inner.tmux_for_run(socket_tmux, server_label)
    }

    pub fn next_fanout_seq(&self) -> u64 {
        self.inner.next_fanout_seq()
    }

    pub fn verified_kiro_resume_enabled(&self) -> bool {
        self.inner.verified_kiro_resume_enabled()
    }

    pub async fn resume_failed_turn_worker(
        &self,
        run_id: &str,
        text: String,
        skip_interrupt: bool,
    ) -> Result<(), boss_engine_runtime::transient_recovery::ResumeTurnError> {
        self.inner.resume_failed_turn_worker(run_id, text, skip_interrupt).await
    }

    pub async fn refresh_worker_liveness(&self) -> Result<bool, tokio::task::JoinError> {
        self.inner.refresh_worker_liveness().await
    }

    pub async fn sweep_waits_and_combine_liveness(
        &self,
        hung_result: Result<bool, tokio::task::JoinError>,
    ) -> Result<bool, tokio::task::JoinError> {
        self.inner.sweep_waits_and_combine_liveness(hung_result).await
    }

    pub fn refresh_hung_workers(
        &self,
        previous: &mut std::collections::HashMap<String, (String, Option<String>)>,
    ) -> bool {
        self.inner.refresh_hung_workers(previous)
    }

    pub fn worker_hung_since(
        &self,
        state: &boss_protocol::LiveWorkerState,
        has_live_background_task: bool,
        now: i64,
    ) -> Option<String> {
        self.inner.worker_hung_since(state, has_live_background_task, now)
    }

    pub async fn resume_kiro_turn_verified(
        &self,
        run: &str,
        text: String,
        skip_interrupt: bool,
    ) -> Result<(), ResumeTurnError> {
        self.inner.resume_kiro_turn_verified(run, text, skip_interrupt).await
    }

    pub fn run_mid_turn_pane_input(&self, run_id: &str) -> boss_engine_driver::MidTurnPaneInput {
        self.inner.run_mid_turn_pane_input(run_id)
    }

    pub fn pane_input_posture_for_run(&self, run_id: &str, slot_id: u8) -> PaneInputPosture {
        self.inner.pane_input_posture_for_run(run_id, slot_id)
    }

    pub fn pane_write_transport_ready(&self, run_id: &str) -> Result<(), String> {
        self.inner.pane_write_transport_ready(run_id)
    }

    pub async fn focus_worker_pane(&self, run_id: &str) -> Result<u8, FocusPaneError> {
        self.inner.focus_worker_pane(run_id).await
    }

    pub async fn send_input_to_worker_with_receipt(
        &self,
        run_id: &str,
        text: String,
    ) -> Result<(u8, Option<String>), SendInputError> {
        self.inner.send_input_to_worker_with_receipt(run_id, text).await
    }

    pub fn boundary_control_for_run(&self, run_id: &str) -> Option<Box<dyn boss_engine_driver::BoundaryControl>> {
        self.inner.boundary_control_for_run(run_id)
    }

    pub fn interrupt_plan_for_run(&self, run_id: &str) -> Option<boss_engine_driver::InterruptPlan> {
        self.inner.interrupt_plan_for_run(run_id)
    }

    pub async fn open_document(&self, path: &str) -> Result<(), OpenDocumentError> {
        self.inner.open_document(path).await
    }

    pub async fn tmux_worker_statuses(&self) -> Vec<boss_protocol::TmuxWorkerStatus> {
        self.inner.tmux_worker_statuses().await
    }

    pub async fn converge_terminal_execution(&self, execution: &WorkExecution, trigger: &str) -> &'static str {
        self.inner.converge_terminal_execution(execution, trigger).await
    }

    pub fn begin_terminal_convergence(&self, run_id: &str) -> bool {
        self.inner.begin_terminal_convergence(run_id)
    }

    pub fn end_terminal_convergence(&self, run_id: &str) {
        self.inner.end_terminal_convergence(run_id)
    }

    pub async fn readopt_progress_ingress(
        &self,
        execution: &WorkExecution,
        driver: Option<std::sync::Arc<dyn boss_engine_driver::AgentDriver>>,
    ) -> IngressReadoption {
        self.inner.readopt_progress_ingress(execution, driver).await
    }

    pub async fn reattach_worker_panes_to_registered_app(&self) {
        self.inner.reattach_worker_panes_to_registered_app().await
    }

    pub async fn reattach_worker_pane_for_run(&self, run_id: &str) -> bool {
        self.inner.reattach_worker_pane_for_run(run_id).await
    }

    pub async fn list_husk_candidates(&self) -> Option<Vec<boss_engine_runtime::tmux_adoption::UntrackedTmuxSession>> {
        self.inner.list_husk_candidates().await
    }

    pub fn set_grok_teardown_settle_window_for_test(&self, window: Duration) {
        self.inner.set_grok_teardown_settle_window_for_test(window)
    }

    pub fn set_grok_teardown_lookup_budget_for_test(&self, budget: Duration) {
        self.inner.set_grok_teardown_lookup_budget_for_test(budget)
    }

    pub fn set_grok_teardown_first_poll_budget_for_test(&self, budget: Duration) {
        self.inner.set_grok_teardown_first_poll_budget_for_test(budget)
    }

    pub fn set_grok_lookup_gate_for_test(
        &self,
        started: std::sync::mpsc::SyncSender<()>,
        proceed: std::sync::mpsc::Receiver<()>,
    ) {
        self.inner.set_grok_lookup_gate_for_test(started, proceed)
    }

    pub fn set_grok_first_poll_gate_for_test(
        &self,
        started: std::sync::mpsc::SyncSender<()>,
        proceed: std::sync::mpsc::Receiver<()>,
    ) {
        self.inner.set_grok_first_poll_gate_for_test(started, proceed)
    }

    pub fn last_grok_teardown_settle_diag_for_test(&self) -> Option<crate::app::tmux_teardown::GrokTeardownSettleDiag> {
        self.inner.last_grok_teardown_settle_diag_for_test()
    }

    pub fn set_grok_ingest_gate_for_test(
        &self,
        started: std::sync::mpsc::SyncSender<()>,
        proceed: std::sync::mpsc::Receiver<()>,
    ) {
        self.inner.set_grok_ingest_gate_for_test(started, proceed)
    }

    pub async fn reap_tmux_worker(&self, execution_id: &str) -> TmuxTeardownOutcome {
        self.inner.reap_tmux_worker(execution_id).await
    }

    pub async fn reap_tmux_worker_with(
        &self,
        tmux: &Tmux,
        execution_id: &str,
        identity: &TmuxIdentity,
    ) -> TmuxTeardownOutcome {
        self.inner.reap_tmux_worker_with(tmux, execution_id, identity).await
    }

    pub fn progression_scope_denial(
        &self,
        peer_class: &PeerClass,
        verb: &str,
        target: &str,
    ) -> Option<WorkerTierDenial> {
        self.inner.progression_scope_denial(peer_class, verb, target)
    }

    pub fn worker_tier_denial(&self, peer_class: &PeerClass, request: &FrontendRequest) -> Option<WorkerTierDenial> {
        self.inner.worker_tier_denial(peer_class, request)
    }

    pub async fn confirm_process_torn_down(&self, execution_id: &str) -> Result<(), String> {
        self.inner.confirm_process_torn_down(execution_id).await
    }
}
