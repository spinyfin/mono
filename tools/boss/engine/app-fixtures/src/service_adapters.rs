//! Concrete service construction for this app adapter's dependency variants.
use super::ServerStateOverrides;
use boss_engine_completion::review_guide_capture::SourcePacketCollector;
use boss_engine_completion::{BranchVerifier, PrDetector, WorkspaceDiffVerifier};
use boss_execution_contracts::{CubeClient, ExecutionRunner};
use boss_work_db::PrStateChecker;
use std::sync::Arc;

/// A cube client whose workspace operations all succeed.
pub fn always_succeeds_cube() -> Arc<dyn CubeClient> {
    Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)
}

/// A runner that reports every execution's worker pane as alive.
pub fn always_succeeds_runner() -> Arc<dyn ExecutionRunner> {
    Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)
}

pub fn with_fakes() -> ServerStateOverrides {
    ServerStateOverrides::builder()
        .cube_client(always_succeeds_cube())
        .execution_runner(always_succeeds_runner())
        .build()
}

pub fn with_source_collector(
    collector: SourcePacketCollector,
    verifier: Arc<dyn BranchVerifier>,
) -> ServerStateOverrides {
    let mut overrides = with_fakes();
    overrides.source_packet_collector = Some(collector);
    overrides.branch_verifier = Some(verifier);
    overrides
}

pub fn with_pr_detector(
    detector: Arc<dyn PrDetector>,
    workspace: Option<Arc<dyn WorkspaceDiffVerifier>>,
    verifier: Option<Arc<dyn BranchVerifier>>,
) -> ServerStateOverrides {
    let mut overrides = with_fakes();
    overrides.pr_detector = Some(detector);
    overrides.branch_verifier = verifier;
    overrides.pr_state_checker = Some(Arc::new(
        boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
            .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
    ));
    overrides.workspace_diff_verifier = workspace;
    overrides
}

pub fn with_pr_state_checker(checker: Arc<dyn PrStateChecker>) -> ServerStateOverrides {
    let mut overrides = with_fakes();
    overrides.pr_state_checker = Some(checker);
    overrides
}

pub fn with_branch_verifier(
    verifier: Arc<dyn BranchVerifier>,
    checker: Option<Arc<dyn PrStateChecker>>,
) -> ServerStateOverrides {
    let mut overrides = with_fakes();
    overrides.branch_verifier = Some(verifier);
    overrides.pr_state_checker = checker;
    overrides
}

pub fn config_at(path: &std::path::Path) -> Arc<boss_engine_runtime::config::RuntimeConfig> {
    Arc::new(boss_engine_runtime::config::RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(path.to_path_buf())
            .db_path(path.join("state.db"))
            .build(),
        None,
    ))
}

pub fn has_live_status_slot(manager: &boss_engine_runtime::live_status_loop::LiveStatusManager, slot: u8) -> bool {
    manager.__fixture_has_slot(slot)
}

pub fn handoff_config() -> (Arc<boss_engine_runtime::config::RuntimeConfig>, tempfile::TempDir) {
    boss_engine_app_test_support::handoff_config!(boss_engine_runtime)
}
