//! Test-only extension methods preserve existing suite vocabulary on production types.
use boss_engine_dispatch::coordinator::ExecutionCoordinator;
use boss_engine_dispatch::dispatch_inflight::InflightDispatches;
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_runtime::run_cost::RunCostCapture;
use boss_execution_contracts::{CubeWorkspaceLease, HostAdapter, WorkerPool};
use boss_protocol::{FrontendEventEnvelope, WorkExecution};
use boss_rpc_session_queue::session_queue::{SessionQueue, SessionSink};
use std::future::Future;
use std::sync::Arc;

pub trait SessionSinkFixtureExt {
    fn next(&self) -> impl Future<Output = Option<FrontendEventEnvelope>> + Send;
}
impl SessionSinkFixtureExt for SessionSink {
    async fn next(&self) -> Option<FrontendEventEnvelope> {
        self.next_laned().await.map(|(_, envelope)| envelope)
    }
}

pub trait SessionQueueFixtureExt {
    fn backdate_oldest_bulk_entry(&mut self, age_ms: u64);
}
impl SessionQueueFixtureExt for SessionQueue {
    fn backdate_oldest_bulk_entry(&mut self, age_ms: u64) {
        if let Some((at, _)) = self.items.front_mut() {
            *at = std::time::Instant::now() - std::time::Duration::from_millis(age_ms);
        }
    }
}

pub trait WorkerPoolFixtureExt {
    fn claim_working(&self, execution: &str, workspace: Option<&str>) -> impl Future<Output = Option<String>> + Send;
    fn idle_count(&self) -> impl Future<Output = usize> + Send;
}
impl WorkerPoolFixtureExt for WorkerPool {
    async fn claim_working(&self, execution: &str, workspace: Option<&str>) -> Option<String> {
        let worker = self.claim_worker(execution, workspace).await?;
        self.mark_working(&worker).await;
        Some(worker)
    }
    async fn idle_count(&self) -> usize {
        self.__fixture_idle_count().await
    }
}

pub trait LiveWorkerFixtureExt {
    fn update_shell_pid(&self, run: &str, pid: i32) -> Option<u8>;
    fn set_persist_boundary(&self, sender: std::sync::mpsc::Sender<()>);
}
impl LiveWorkerFixtureExt for LiveWorkerStateRegistry {
    fn set_persist_boundary(&self, sender: std::sync::mpsc::Sender<()>) {
        self.__fixture_set_persist_boundary(sender);
    }
    fn update_shell_pid(&self, run: &str, pid: i32) -> Option<u8> {
        self.__fixture_update_shell_pid(run, pid)
    }
}

pub trait RunCostFixtureExt {
    fn drain_delayed_recapture(&self, execution: &str) -> impl Future<Output = ()> + Send;
}
impl RunCostFixtureExt for RunCostCapture {
    async fn drain_delayed_recapture(&self, execution: &str) {
        self.__fixture_drain_delayed_recapture(execution).await;
    }
}

/// Observable result of restoring preserved work, without exporting dispatch internals.
pub struct RecoveredWork {
    pub predecessor: String,
    pub has_work: bool,
}

pub trait CoordinatorFixtureExt {
    fn inflight_dispatches(&self) -> &InflightDispatches;
    fn recover_execution_bookmark_for_test(
        &self,
        execution: &WorkExecution,
        lease: &CubeWorkspaceLease,
        adapter: &Arc<dyn HostAdapter>,
        repo: &str,
        goto: Option<u64>,
        reconcile: Option<u64>,
    ) -> impl Future<Output = anyhow::Result<Option<RecoveredWork>>> + Send;
}
impl CoordinatorFixtureExt for ExecutionCoordinator {
    fn inflight_dispatches(&self) -> &InflightDispatches {
        self.__fixture_inflight_dispatches()
    }
    async fn recover_execution_bookmark_for_test(
        &self,
        execution: &WorkExecution,
        lease: &CubeWorkspaceLease,
        adapter: &Arc<dyn HostAdapter>,
        repo: &str,
        goto: Option<u64>,
        reconcile: Option<u64>,
    ) -> anyhow::Result<Option<RecoveredWork>> {
        Ok(self
            .__fixture_recover_execution_bookmark_for_test(execution, lease, adapter, repo, goto, reconcile)
            .await?
            .map(|recovered| RecoveredWork {
                predecessor: recovered.predecessor,
                has_work: recovered.has_work,
            }))
    }
}
