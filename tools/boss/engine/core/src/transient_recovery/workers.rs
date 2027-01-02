//! Worker delivery and teardown contracts shared by recovery policies.

use super::{CubeClient, HostAdapterProvider, PaneReleaseOutcome};
use async_trait::async_trait;
use std::sync::Arc;

/// Why an in-place failed-turn resume did not start a new turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTurnError {
    /// The worker is still live (or its liveness could not be ruled out), so
    /// credit-rate recovery should preserve the session for bounded retries
    /// and human inspection instead of reaping and requeueing.
    Resumable(String),
    /// The worker, pane, or session identity is gone or terminal, so in-place
    /// retries cannot succeed and credit-rate recovery should requeue.
    WorkerLost(String),
}

impl ResumeTurnError {
    pub fn message(&self) -> &str {
        match self {
            Self::Resumable(message) | Self::WorkerLost(message) => message,
        }
    }

    pub fn into_message(self) -> String {
        match self {
            Self::Resumable(message) | Self::WorkerLost(message) => message,
        }
    }

    pub fn is_worker_lost(&self) -> bool {
        matches!(self, Self::WorkerLost(_))
    }
}

impl std::fmt::Display for ResumeTurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ResumeTurnError {}

/// Inject text into a live worker's REPL without tearing it down.
/// The recovery sweep uses this to nudge an idle-but-wedged worker
/// before falling back to the heavier orphan+respawn path.
#[async_trait]
pub trait WorkerNudger: Send + Sync {
    async fn nudge_worker(&self, run_id: &str, text: String) -> Result<(), String>;

    fn verified_kiro_resume_enabled(&self) -> bool {
        true
    }

    /// Resume a corroborated turn failure through the driver's admission control.
    /// Skip interruption when cancellation was already sent or the failure must
    /// only be retried at its observed idle prompt.
    async fn resume_failed_turn_worker(
        &self,
        run_id: &str,
        text: String,
        _skip_interrupt: bool,
    ) -> Result<(), ResumeTurnError> {
        self.nudge_worker(run_id, text)
            .await
            .map_err(ResumeTurnError::Resumable)
    }

    /// Settle a persisted failed-turn delivery without starting another retry.
    async fn settle_failed_turn_worker(&self, _run_id: &str) -> Result<(), String> {
        Ok(())
    }

    /// Continue a native turn that the provider throttled. The turn has
    /// already ended, so no interrupt is sent; the driver releases only its
    /// own un-started placeholder prompt before admitting the continuation.
    async fn resume_throttled_turn_worker(&self, run_id: &str, text: String) -> Result<(), ResumeTurnError> {
        self.resume_failed_turn_worker(run_id, text, true).await
    }

    /// Runtime kill switch lookup. Sessions without a flag store use the
    /// registered default.
    fn feature_enabled(&self, flag: &str) -> bool {
        crate::feature_flags::REGISTRY
            .iter()
            .chain(boss_provider_stall::flags::FLAGS.iter().map(|entry| &entry.spec))
            .find(|spec| spec.name == flag)
            .is_some_and(|spec| spec.default_enabled)
    }

    /// End a still-looping native turn so an in-place credit resume can admit.
    async fn interrupt_credit_worker(&self, _run_id: &str) -> Result<(), String> {
        Ok(())
    }

    /// Read the current visible pane for drivers whose interactive failures
    /// are not always written to their native transcript.
    async fn capture_worker(&self, _run_id: &str) -> Result<String, String> {
        Err("pane capture unavailable".into())
    }

    /// Push the current `LiveWorkerState` snapshot to UI subscribers
    /// (the macOS app's Agents tab, `bossctl agents list --json` topic
    /// subscribers, …). Called after a direct registry write — e.g.
    /// [`super::LiveWorkerStateRegistry::set_recovery_status`] — that bypasses
    /// the normal hook-driven `apply_event` + broadcast path, so the
    /// recovery banner shows up promptly instead of waiting for the
    /// next unrelated broadcast. Default no-op keeps
    /// [`NoopWorkerNudger`] and other test doubles trivial.
    async fn broadcast_live_states(&self) {}
}

/// Tears down a recovered worker's tmux pane and hands the pool slot back
/// only when that teardown is confirmed.
///
/// Production wires this to `boss_engine::app::ServerState::release_worker_pane`,
/// the same confirmed-teardown path completion / stale-worker / spawn-ack
/// already use. Callers must **not** also
/// [`super::ExecutionCoordinator::release_worker_and_kick`]: that is how this
/// sweep used to advertise a slot free while the tmux pane was still live,
/// poisoning it `SlotBusy` until restart. Confirmed release (or an
/// already-released reply) frees the slot; a deadline expiry, transport
/// error, unexpected response, or absent app session is unconfirmed and
/// the claim stays held.
#[async_trait]
pub trait TransientRecoveryReaper: Send + Sync {
    /// Tear down the worker's tmux pane (if any) for `execution_id` and
    /// release resources only once that teardown is confirmed. Idempotent:
    /// a slot with no pane is a no-op.
    ///
    /// Reports whether the worker is confirmed gone. Only
    /// [`PaneReleaseOutcome::Reaped`] lets the caller preserve the run's
    /// work and return its cube workspace lease; on
    /// [`PaneReleaseOutcome::NoLiveWorker`] (nothing was mapped to reap, which
    /// includes a worker still mid-spawn) the lease must stay put.
    async fn reap_worker(&self, execution_id: &str) -> PaneReleaseOutcome;
}

/// Collaborators of the transient-recovery loop that reach live workers and
/// the cube workspaces they hold.
pub struct RecoveryWorkers {
    pub nudger: Arc<dyn WorkerNudger>,
    pub reaper: Arc<dyn TransientRecoveryReaper>,
    /// Cube registry and lease operations, used to preserve a resumed run's
    /// work and return its workspace lease once its pane is gone.
    pub cube_client: Arc<dyn CubeClient>,
    /// Resolves the owning host's adapter, so a remote run's workspace can be
    /// probed and its lease released from here.
    pub host_adapters: Arc<dyn HostAdapterProvider>,
}

/// No-op nudger used in tests and contexts without an app session.
/// Always returns `Err`, which causes the sweep to fall through to
/// the orphan+respawn path — preserving pre-nudge test behaviour.
pub struct NoopWorkerNudger;

#[async_trait]
impl WorkerNudger for NoopWorkerNudger {
    async fn nudge_worker(&self, _run_id: &str, _text: String) -> Result<(), String> {
        Err("no nudger configured".into())
    }
}
