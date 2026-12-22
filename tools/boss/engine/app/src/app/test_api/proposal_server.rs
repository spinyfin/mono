//! Server constructors shared by proposal integration suites.

pub use super::TestServer as ServerState;
pub use super::TestServer;
pub use super::{ServerStateOverrides, test_credentials};
pub use crate::app::Credentials;
use anyhow::Result;
use boss_engine_runtime::config::RuntimeConfig;
use std::sync::Arc;

/// Build a `ServerState` backed by a throwaway on-disk DB. The returned
/// `TempDir` must be kept alive for as long as the `ServerState` is used —
/// dropping it deletes the backing `state.db`.
pub fn test_server_state() -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides::default())
}

pub fn test_server_state_with_flag_registries(
    flags: Vec<boss_feature_flags::FeatureFlagSpec>,
    experiments: Vec<boss_feature_flags::ExperimentSpec>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        feature_flag_registries: Some((flags, experiments)),
        ..Default::default()
    })
}

pub fn test_server_state_with_overrides(overrides: ServerStateOverrides) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_credentials(overrides, test_credentials())
}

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
pub fn test_server_state_with_fakes() -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        ..Default::default()
    })
}

/// Build a server with deterministic PR state for comment submission.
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
pub fn test_server_state_with_source_collector(
    collector: boss_engine_completion::review_guide_capture::SourcePacketCollector,
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        source_packet_collector: Some(collector),
        branch_verifier: Some(branch_verifier),
        ..Default::default()
    })
}

/// Like [`test_server_state_with_fakes`], but also swaps in a fake
/// [`boss_engine_completion::PrDetector`] so a test that drives the `run_done`
/// delivery path through the real RPC handler gets a deterministic
/// branch-keyed detection result instead of the sandbox's denied `gh`
/// process-exec (which the engine correctly reads as "GitHub unreachable",
/// not as "no PR"). `workspace_diff_verifier` likewise replaces the
/// jj-subprocess workspace check when a test supplies explicit evidence.
pub fn test_server_state_with_fakes_and_pr_detector(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_fakes_pr_detector_and_verifier(pr_detector, workspace_diff_verifier, None)
}

pub fn test_server_state_with_fakes_pr_detector_and_verifier(
    pr_detector: Arc<dyn boss_engine_completion::PrDetector>,
    workspace_diff_verifier: Option<Arc<dyn boss_engine_completion::WorkspaceDiffVerifier>>,
    branch_verifier: Option<Arc<dyn boss_engine_completion::BranchVerifier>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        pr_detector: Some(pr_detector),
        branch_verifier,
        pr_state_checker: Some(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
        )),
        workspace_diff_verifier,
        ..Default::default()
    })
}

/// [`boss_engine_completion::PrDetector`] stub returning one canned status for
/// every branch.
pub struct FixedPrDetector(pub boss_engine_completion::PrStatus);

#[async_trait::async_trait]
impl boss_engine_completion::PrDetector for FixedPrDetector {
    async fn detect_pr(
        &self,
        _repo_remote_url: &str,
        _expected_branch: &str,
    ) -> anyhow::Result<boss_engine_completion::PrStatus> {
        Ok(self.0.clone())
    }
}

/// [`boss_engine_completion::BranchVerifier`] stub whose `fetch_pr_head_ref`
/// answers a branch the test sets after it knows the execution id (the
/// server state — and so the verifier — exists before the execution does).
#[derive(Default)]
pub struct SettableHeadRefVerifier {
    head_ref: std::sync::Mutex<Option<String>>,
}

impl SettableHeadRefVerifier {
    pub fn set_head_ref(&self, branch: &str) {
        *self.head_ref.lock().unwrap() = Some(branch.to_owned());
    }
}

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for SettableHeadRefVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, _pr_number: u64) -> anyhow::Result<String> {
        self.head_ref
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("head ref not configured"))
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_diff_line_count(&self, _: &str, _: &str, _: &str) -> anyhow::Result<u64> {
        Ok(999)
    }
    async fn fetch_pr_base_ref(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("main".into())
    }
    async fn fetch_diff_signature(&self, _: &str, _: &str, _: &str) -> anyhow::Result<String> {
        Ok("sig".into())
    }
    async fn fetch_pr_title_and_body(&self, _: &str, _: u64) -> anyhow::Result<(String, String)> {
        Ok((String::new(), String::new()))
    }
}

pub fn test_server_state_with_fakes_and_branch_verifier(
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    test_server_state_with_fakes_branch_verifier_and_pr_state(branch_verifier, None)
}

pub fn test_server_state_with_fakes_branch_verifier_and_pr_state(
    branch_verifier: Arc<dyn boss_engine_completion::BranchVerifier>,
    pr_state_checker: Option<Arc<dyn boss_work_db::PrStateChecker>>,
) -> (Arc<ServerState>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state = ServerState::from_config(
        cfg,
        ServerStateOverrides {
            cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
            execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
            branch_verifier: Some(branch_verifier),
            pr_state_checker,
            ..Default::default()
        },
    );
    (Arc::new(state), temp)
}

/// Register a worker with activity at
/// [`boss_protocol::WorkerActivity::Working`] (a PreToolUse with no
/// balancing Stop). Used to assert the typed-input guard refuses
/// mid-turn injection.
pub fn register_working_worker(server_state: &ServerState, run_id: &str, slot_id: u8) {
    register_working_worker_inner(&server_state.inner, run_id, slot_id);
}

/// Head ref per PR number, so one test can tell the origin PR from the new PR.
pub struct PerPrHeadRefVerifier(pub Arc<std::sync::Mutex<std::collections::HashMap<u64, String>>>);

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for PerPrHeadRefVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, pr_number: u64) -> anyhow::Result<String> {
        self.0
            .lock()
            .unwrap()
            .get(&pr_number)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no head ref for PR {pr_number}"))
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_diff_line_count(&self, _: &str, _: &str, _: &str) -> anyhow::Result<u64> {
        Ok(999)
    }
    async fn fetch_pr_base_ref(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("main".into())
    }
    async fn fetch_diff_signature(&self, _: &str, _: &str, _: &str) -> anyhow::Result<String> {
        Ok("sig".into())
    }
    async fn fetch_pr_title_and_body(&self, _: &str, _: u64) -> anyhow::Result<(String, String)> {
        Ok((String::new(), String::new()))
    }
}

impl boss_work_db::PrStateChecker for PerPrHeadRefVerifier {
    fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
        Ok(boss_work_db::PrOpenState::Open)
    }
    fn inspect(&self, url: &str) -> anyhow::Result<boss_work_db::PrInspect> {
        let number = boss_github::pr_url::pr_number_from_url(url).unwrap();
        Ok(boss_work_db::PrInspect {
            open_state: boss_work_db::PrOpenState::Open,
            head_sha: None,
            head_ref_name: self.0.lock().unwrap().get(&number).cloned(),
        })
    }
}

pub(in crate::app) fn register_working_worker_inner(server_state: &crate::app::ServerState, run_id: &str, slot_id: u8) {
    use boss_protocol::{WorkerActivity, WorkerEvent};
    server_state.worker_registry.register_run_slot(run_id, slot_id);
    server_state
        .live_worker_states
        .register_spawn(slot_id, run_id.to_owned(), "claude-opus-4-7", 0, None);
    server_state.live_worker_states.apply_event(
        slot_id,
        &WorkerEvent::PreToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
    );
    assert_eq!(
        server_state.live_worker_states.get(slot_id).unwrap().activity,
        WorkerActivity::Working,
        "register_working_worker precondition: slot must be Working",
    );
}

impl TestServer {
    pub async fn refresh_decisions(&self, force: bool) {
        use crate::app::decision_notifications::DecisionNotifications;
        self.topic_broker.refresh_decisions(&self.work_db, force).await;
    }

    pub fn new_arc_with_app_pid_and_merge_probe(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
    ) -> Result<Arc<Self>> {
        Self::new_arc_with_credentials(cfg, app_pid, control_token, overrides, test_credentials())
    }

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

    pub fn set_bg_coordinator_pid(&self, pid: Option<libc::pid_t>) {
        self.inner.set_bg_coordinator_pid(pid);
    }

    pub fn bind_gatekeeper_event(&self, binding: Option<boss_work_db::gatekeeper_guard::GatekeeperBinding>) {
        self.inner.bind_gatekeeper_event(binding);
    }

    pub fn classify_peer(&self, pid: Option<libc::pid_t>) -> crate::app::PeerClass {
        self.inner.classify_peer(pid)
    }

    pub fn live_worker_states_snapshot(&self) -> Vec<boss_protocol::LiveWorkerState> {
        self.inner.live_worker_states_snapshot()
    }
}
