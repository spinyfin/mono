//! Completion test helpers instantiated against the production completion,
//! execution and observation types.
//!
//! The implementations live in `boss_completion_fixture_recipes` and
//! `boss_execution_fixture_recipes`; this crate only supplies the names they
//! expand against. A test binary that links the production
//! `WorkerCompletionHandler` can use these without recompiling the completion
//! library with its `test-support` feature.

use std::collections::HashMap;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use boss_engine_completion::background_children::BackgroundActivityProbe;
use boss_engine_completion::nudge_breaker::MIN_RENUDGE_INTERVAL;
use boss_engine_completion::workspace_lease_release::EmptyOccupancy;
pub use boss_engine_completion::*;
use boss_execution_contracts::ExecutionPublisher;
use boss_host_execution::types::{CubeRepoSummary, CubeWorkspaceStatus};
use boss_observation_contracts::{MergeProbe, OpenPrCiStatus, OpenPrMergeability, PrLifecycleProbe, PrLifecycleState};
use boss_pr_review_sources::SourcePacket;
use boss_protocol::FrontendEvent;
use boss_work_db::{FakePrStateChecker, PrOpenState, WorkDb};
use tokio::sync::Mutex;

pub use boss_work_db_test_support::report_pr_created;

/// Binds the shared cube stub recipe to the production execution contracts.
macro_rules! stub_cube_client {
    ($ty:ty { $($body:tt)* }) => {
        ::boss_execution_fixture_recipes::stub_cube_client!([::boss_execution_contracts] $ty { $($body)* });
    };
}

::boss_execution_fixture_recipes::recording_publisher!();
::boss_completion_fixture_recipes::stub_pr_detector!();
::boss_completion_fixture_recipes::stub_workspace_diff_verifier!();
::boss_completion_fixture_recipes::stub_branch_verifier!();
::boss_completion_fixture_recipes::recording_probe_queuer!();
::boss_completion_fixture_recipes::recording_completion_services!();
::boss_completion_fixture_recipes::completion_test_harness!();
::boss_completion_fixture_recipes::fixed_completion_probes!();
::boss_completion_fixture_recipes::assistant_transcript_fixture!();

fn noop_collaborators() -> CompletionCollaborators {
    ::boss_completion_fixture_recipes::noop_completion_collaborators!()
}

mod controls;
use boss_engine_completion::review_guide_capture::{PacketCollectFn, SourcePacketCollector};
pub use controls::{CompletionFixtureExt, SourcePacketCollectorFixtureExt};
use std::sync::atomic::{AtomicUsize, Ordering};

boss_completion_fixture_recipes::counting_source_collector!();

/// Lets suites that alias this crate as `boss_engine_completion` import helpers from
/// `boss_engine_completion::tests`.
pub mod tests {
    pub use super::*;
}

pub fn integration_handler(db: Arc<WorkDb>, pr_url: &str) -> WorkerCompletionHandler {
    TestHarness::new(db, StubPrDetector::ok(Some(pr_url))).handler
}
