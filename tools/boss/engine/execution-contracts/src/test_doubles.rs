//! Test doubles over the execution contracts, shared by every crate that
//! exercises completion, dispatch or sweeps against a fake cube and publisher.
//! Compiled only with the `test-support` feature.

use std::ops::Deref;
use std::path::Path;

use anyhow::Result;
use async_trait::async_trait;
use boss_protocol::FrontendEvent;
use tokio::sync::Mutex;

use std::sync::Arc;

use crate::{
    CubeChangeHandle, CubeClient, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
    ExecutionCubes, ExecutionPublisher, ResolvedExecutionCube,
};

#[doc(hidden)]
pub use boss_protocol::{WorkExecution, WorkItem};

/// A [`CubeClient`] test double that never touches cube. Every method
/// panics with `unimplemented!()` except `list_workspaces`/`list_repos`,
/// which return an empty vector.
///
/// The sweep test modules (`dead_pid_sweep`, `orphan_sweep`,
/// `pool_claim_sweep`, `stale_worker_sweep`) drive coordinators whose
/// cube interactions are never exercised, so this single stub replaces
/// the byte-identical copy each used to hand-roll.
pub struct NoopCube;

#[async_trait]
impl CubeClient for NoopCube {
    async fn ensure_repo(&self, _: &str) -> Result<CubeRepoHandle> {
        unimplemented!()
    }
    async fn lease_workspace(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        unimplemented!()
    }
    async fn create_change(&self, _: &Path, _: &str) -> Result<CubeChangeHandle> {
        unimplemented!()
    }
    async fn goto_workspace(&self, _: &Path, _: u64) -> Result<()> {
        unimplemented!()
    }
    async fn release_workspace(&self, _: &str) -> Result<()> {
        unimplemented!()
    }
    async fn workspace_status(&self, _: &Path) -> Result<CubeWorkspaceStatus> {
        unimplemented!()
    }
    async fn heartbeat_lease(&self, _: &str, _: Option<u64>) -> Result<()> {
        unimplemented!()
    }
    async fn force_release_lease(&self, _: &str, _: Option<&str>) -> Result<()> {
        unimplemented!()
    }
    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        Ok(vec![])
    }
    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        Ok(vec![])
    }
    async fn positioned_parent(&self, _: &Path) -> Result<String> {
        Ok("test-positioned-parent".into())
    }
}

/// Implement [`CubeClient`](crate::CubeClient) for a test
/// double, spelling out only the methods a given test actually drives.
/// Every trait method left unlisted is filled in with `unimplemented!()`,
/// which is exactly what a double wants for the paths it never exercises.
///
/// Overrides are written as ordinary `async fn`s with their real bodies
/// and **must appear in the trait's declaration order** (the order the
/// arms below enumerate: `ensure_repo`, `lease_workspace`, `create_change`,
/// `goto_workspace`, `goto_workspace_revision`, `rebase_workspace`,
/// `rebase_workspace_no_push`, `push_resolution`, `release_workspace`,
/// `workspace_status`, `heartbeat_lease`, `force_release_lease`,
/// `list_workspaces`, `list_repos`).
/// `goto_workspace_revision`, `rebase_workspace`, `rebase_workspace_no_push`,
/// and `push_resolution` all have trait defaults (erroring), so leaving any
/// unlisted keeps that default rather than an
/// `unimplemented!()`. The macro emits the `#[async_trait]` impl for you.
///
/// ```ignore
/// stub_cube_client! { RecordingCube {
///     async fn release_workspace(&self, lease_id: &str) -> Result<()> {
///         self.releases.lock().await.push(lease_id.to_owned());
///         Ok(())
///     }
/// } }
/// ```
#[macro_export]
macro_rules! stub_cube_client {
    ($ty:ty { $($body:tt)* }) => {
        $crate::test_doubles::__recipes::stub_cube_client!([$crate] $ty { $($body)* });
    };
}

#[doc(hidden)]
pub use boss_execution_fixture_recipes as __recipes;

/// Implement [`HostAdapter`](crate::HostAdapter) for a test
/// double, spelling out only the methods a given test drives. Every
/// workspace-lifecycle method and `spawn_worker` left unlisted is filled
/// in with `unimplemented!()`; `command_repr` defaults to `None`; and the
/// four trait-defaulted methods (`read_transcript_tail_bytes`,
/// `reattach_events_forward`, `probe_remote_worker_alive`,
/// `read_worker_log_tail`) fall through to their trait defaults unless
/// overridden.
///
/// `host_id` has no universal default and **must be listed first**;
/// remaining overrides follow in the trait's declaration order.
#[macro_export]
macro_rules! stub_host_adapter {
    ($ty:ty { $($body:tt)* }) => {
        $crate::test_doubles::__recipes::stub_host_adapter!([$crate] [$crate::test_doubles] $ty { $($body)* });
    };
}

::boss_execution_fixture_recipes::recording_publisher!();

/// Test-only routing for shared cube clients, including heartbeat fixtures.
/// The implementation lives with the trait because downstream crates cannot
/// implement this external trait for the external Arc type (the orphan rule).
/// Route every execution to the one cube — the single-cube shape tests model,
/// which is exactly right for a local-only engine. Multi-host routing needs
/// its own fixture, because a stub that answers for every execution cannot
/// tell a correctly routed call from a misrouted one.
#[async_trait]
impl<T: CubeClient + 'static> ExecutionCubes for Arc<T> {
    async fn cube_for_execution(&self, _execution_id: &str) -> Result<ResolvedExecutionCube> {
        Ok(ResolvedExecutionCube {
            cube: Arc::clone(self) as Arc<dyn CubeClient>,
            host_id: "local".to_owned(),
            host_adapter: None,
        })
    }
}
