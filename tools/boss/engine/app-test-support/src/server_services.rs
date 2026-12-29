//! Deterministic collaborators for fixture server construction.
//! The app maps this small bundle into its private construction overrides.
use boss_engine_completion::review_guide_capture::SourcePacketCollector;
use boss_engine_completion::{BranchVerifier, PrDetector, WorkspaceDiffVerifier};
use boss_execution_contracts::{CubeClient, ExecutionRunner};
use boss_work_db::PrStateChecker;
use std::sync::Arc;

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
pub struct FixtureServices {
    pub cube_client: Option<Arc<dyn CubeClient>>,
    pub execution_runner: Option<Arc<dyn ExecutionRunner>>,
    pub branch_verifier: Option<Arc<dyn BranchVerifier>>,
    pub workspace_diff_verifier: Option<Arc<dyn WorkspaceDiffVerifier>>,
    pub source_packet_collector: Option<SourcePacketCollector>,
    pub pr_detector: Option<Arc<dyn PrDetector>>,
    pub pr_state_checker: Option<Arc<dyn PrStateChecker>>,
}

pub fn with_fakes() -> FixtureServices {
    FixtureServices {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        ..Default::default()
    }
}

pub fn with_source_collector(collector: SourcePacketCollector, verifier: Arc<dyn BranchVerifier>) -> FixtureServices {
    FixtureServices {
        source_packet_collector: Some(collector),
        branch_verifier: Some(verifier),
        ..with_fakes()
    }
}

pub fn with_pr_detector(
    detector: Arc<dyn PrDetector>,
    workspace: Option<Arc<dyn WorkspaceDiffVerifier>>,
    verifier: Option<Arc<dyn BranchVerifier>>,
) -> FixtureServices {
    FixtureServices {
        pr_detector: Some(detector),
        branch_verifier: verifier,
        pr_state_checker: Some(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
        )),
        workspace_diff_verifier: workspace,
        ..with_fakes()
    }
}

pub fn with_pr_state_checker(checker: Arc<dyn PrStateChecker>) -> FixtureServices {
    FixtureServices {
        pr_state_checker: Some(checker),
        ..with_fakes()
    }
}

pub fn with_branch_verifier(
    verifier: Arc<dyn BranchVerifier>,
    checker: Option<Arc<dyn PrStateChecker>>,
) -> FixtureServices {
    FixtureServices {
        branch_verifier: Some(verifier),
        pr_state_checker: checker,
        ..with_fakes()
    }
}
