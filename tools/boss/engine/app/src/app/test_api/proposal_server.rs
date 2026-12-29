//! Server constructors shared by proposal integration suites.

pub use super::ServerStateOverrides;
#[doc(inline)]
pub use super::TestServer as ServerState;
#[doc(inline)]
pub use super::TestServer;
#[cfg(test)]
pub use super::test_credentials;
#[doc(inline)]
pub use crate::app::Credentials;
use anyhow::Result;
use boss_engine_runtime::config::RuntimeConfig;
use std::sync::Arc;

/// Build a `ServerState` backed by a throwaway on-disk DB. The returned
/// `TempDir` must be kept alive for as long as the `ServerState` is used —
/// dropping it deletes the backing `state.db`.
#[cfg(test)]
pub fn test_server_state() -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides::default())
}

#[cfg(test)]
pub fn test_server_state_with_flag_registries(
    flags: Vec<boss_feature_flags::FeatureFlagSpec>,
    experiments: Vec<boss_feature_flags::ExperimentSpec>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        feature_flag_registries: Some((flags, experiments)),
        ..Default::default()
    })
}

#[cfg(test)]
pub fn test_server_state_with_overrides(overrides: ServerStateOverrides) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_credentials(overrides, test_credentials())
}

#[cfg(test)]
pub fn test_server_state_with_credentials(
    overrides: ServerStateOverrides,
    credentials: Credentials,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let (server, dir) = TestServer::with_credentials(overrides, credentials);
    (Arc::new(server), dir)
}

/// Like [`test_server_state`], but wires
/// [`boss_engine_runtime::test_support::AlwaysSucceedsCube`] /
/// [`boss_engine_runtime::test_support::AlwaysSucceedsRunner`] in place of the
/// production `CommandCubeClient` / `PaneSpawnRunner`. Use this for any
/// app-level test that drives a dispatch far enough to reach a real
/// `drain_ready_queue` claim — the production collaborators shell out to
/// the real `cube` binary and spawn a real pane, which makes such a test
/// both side-effecting and dependent on host state (pool/capability/
/// scheduling) rather than deterministic.
#[cfg(test)]
pub fn test_server_state_with_fakes() -> (Arc<ServerState>, tempfile::TempDir) {
    let (server, dir) = TestServer::with_fakes();
    (Arc::new(server), dir)
}

/// Build a server with deterministic PR state for comment submission.
#[cfg(test)]
pub fn test_server_state_with_pr_state_checker(
    checker: Arc<dyn boss_work_db::PrStateChecker>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let (server, temp) = super::test_server_state_with_pr_state_checker(checker);
    (Arc::new(server), temp)
}

/// Like [`test_server_state_with_fakes`], but also swaps in a fake
/// [`boss_engine_completion::BranchVerifier`] so a test that drives a real
/// `ServerState` through the production events-socket dispatch path (rather
/// than calling a completion-handler method directly) can make the GitHub
/// head-fetch fail deterministically. This reproduces an unreachable
/// completion seam without a live network call and without relying on the
/// test sandbox's `gh` process-exec denial to fail the call for us.
#[cfg(test)]
pub fn test_server_state_with_source_collector(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(super::source_collector_overrides(collector, branch_verifier))
}

/// Like [`test_server_state_with_fakes`], but supplies a fake
/// [`boss_engine_completion::PrDetector`] so a test that drives the `run_done`
/// delivery path through the real RPC handler gets a deterministic
/// branch-keyed detection result instead of the sandbox's denied `gh`
/// process-exec (which the engine correctly reads as "GitHub unreachable",
/// not as "no PR"). `workspace_diff_verifier` likewise replaces the
/// jj-subprocess workspace check when a test supplies explicit evidence.
#[cfg(test)]
pub fn test_server_state_with_fakes_and_pr_detector(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_fakes_pr_detector_and_verifier(pr_detector, workspace_diff_verifier, None)
}

#[cfg(test)]
pub fn test_server_state_with_fakes_pr_detector_and_verifier(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(super::fakes_pr_detector_overrides(
        pr_detector,
        workspace_diff_verifier,
        branch_verifier,
    ))
}

#[cfg(test)]
pub use super::proposal_fakes::{FixedPrDetector, PerPrHeadRefVerifier, SettableHeadRefVerifier};

#[cfg(test)]
pub fn test_server_state_with_fakes_and_branch_verifier(
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_fakes_branch_verifier_and_pr_state(branch_verifier, None)
}

#[cfg(test)]
pub fn test_server_state_with_fakes_branch_verifier_and_pr_state(
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
    pr_state_checker: Option<Arc<dyn boss_work_db::PrStateChecker>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = super::service_adapters::config_at(temp.path());
    let state = ServerState::from_config(
        cfg,
        super::service_adapters::with_branch_verifier(branch_verifier, pr_state_checker),
    );
    (Arc::new(state), temp)
}

/// Register a worker with activity at
/// [`boss_protocol::WorkerActivity::Working`] (a PreToolUse with no
/// balancing Stop). Used to assert the typed-input guard refuses
/// mid-turn injection.
#[cfg(test)]
pub fn register_working_worker(server_state: &ServerState, run_id: &str, slot_id: u8) {
    register_working_worker_inner(&server_state.inner, run_id, slot_id);
}

#[cfg(test)]
pub(in crate::app) fn register_working_worker_inner(server_state: &crate::app::ServerState, run_id: &str, slot_id: u8) {
    boss_engine_app_test_support::worker_helpers::register_working_worker(server_state, run_id, slot_id);
}

impl TestServer {
    /// Fixture-only forwarder of the production `refresh_decisions` operation. Shipped binaries
    /// must not call this.
    pub async fn refresh_decisions(&self, force: bool) {
        use crate::app::decision_notifications::DecisionNotifications;
        self.topic_broker.refresh_decisions(&self.work_db, force).await;
    }

    #[cfg(test)]
    pub fn new_arc_with_app_pid_and_merge_probe(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Arc<Self>> {
        Self::new_arc_with_credentials(cfg, app_pid, control_token, overrides, test_credentials())
    }

    /// Fixture-only forwarder of the production `new_arc_with_credentials` operation. Shipped
    /// binaries must not call this.
    pub fn new_arc_with_credentials(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> Result<Arc<Self>> {
        let state =
            crate::app::ServerState::new_arc_with_credentials(cfg, app_pid, control_token, overrides, credentials)?;
        Ok(Arc::new(super::wrap_state(state)))
    }

    /// Fixture-only forwarder of the production `set_bg_coordinator_pid` operation. Shipped
    /// binaries must not call this.
    pub fn set_bg_coordinator_pid(&self, pid: Option<libc::pid_t>) {
        self.inner.set_bg_coordinator_pid(pid);
    }

    /// Fixture-only forwarder of the production `bind_gatekeeper_event` operation. Shipped binaries
    /// must not call this.
    pub fn bind_gatekeeper_event(&self, binding: Option<boss_work_db::gatekeeper_guard::GatekeeperBinding>) {
        self.inner.bind_gatekeeper_event(binding);
    }

    /// Fixture-only forwarder of the production `classify_peer` operation. Shipped binaries must
    /// not call this.
    pub fn classify_peer(&self, pid: Option<libc::pid_t>) -> crate::app::PeerClass {
        self.inner.classify_peer(pid)
    }

    /// Fixture-only forwarder of the production `live_worker_states_snapshot` operation. Shipped
    /// binaries must not call this.
    pub fn live_worker_states_snapshot(&self) -> Vec<boss_protocol::LiveWorkerState> {
        self.inner.live_worker_states_snapshot()
    }
}
