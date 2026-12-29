//! Production-contract `CubeClient` and `ExecutionRunner` test doubles that
//! always succeed with fixed canned values.
//!
//! Implemented directly against production `boss_execution_contracts` without
//! depending on the `test-support` feature or `stub_cube_client!`, which uses
//! `$crate::CubeClient` and therefore cannot target the production contract
//! from a fixture-feature crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use boss_engine_recovery::execution_bookmark::ExecutionBookmark;
use boss_execution_contracts::{CubeClient, ExecutionRunner, RunOutcome, RunWaitState};
use boss_host_execution::types::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};
use boss_protocol::{WorkExecution, WorkItem};

/// A production [`CubeClient`] double that always succeeds with fixed canned values.
pub struct AlwaysSucceedsCube;

/// A production [`ExecutionRunner`] double that reports `WorkerPaneAlive`.
pub struct AlwaysSucceedsRunner;

pub fn always_succeeds_cube() -> Arc<dyn CubeClient> {
    Arc::new(AlwaysSucceedsCube)
}

pub fn always_succeeds_runner() -> Arc<dyn ExecutionRunner> {
    Arc::new(AlwaysSucceedsRunner)
}

#[async_trait]
impl CubeClient for AlwaysSucceedsCube {
    async fn ensure_repo(&self, _origin: &str) -> Result<CubeRepoHandle> {
        Ok(CubeRepoHandle {
            repo_id: "test-repo".to_owned(),
        })
    }

    async fn lease_workspace(
        &self,
        _repo_id: &str,
        _task: &str,
        prefer_workspace_id: Option<&str>,
        _allow_dirty: bool,
        _exclude_workspace_ids: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        let workspace_id = prefer_workspace_id
            .map(str::to_owned)
            .unwrap_or_else(|| "test-workspace-001".to_owned());
        Ok(CubeWorkspaceLease {
            lease_id: "test-lease-1".to_owned(),
            workspace_path: PathBuf::from(format!("/tmp/{workspace_id}")),
            workspace_id,
            dirty_verified: None,
        })
    }

    async fn create_change(&self, _workspace_path: &Path, _title: &str) -> Result<CubeChangeHandle> {
        Ok(CubeChangeHandle {
            change_id: "test-change-1".to_owned(),
        })
    }

    async fn goto_workspace(&self, _workspace_path: &Path, _pr: u64) -> Result<()> {
        Ok(())
    }

    async fn goto_workspace_revision(&self, _workspace_path: &Path, _sha: &str) -> Result<()> {
        Ok(())
    }

    async fn release_workspace(&self, _lease_id: &str) -> Result<()> {
        Ok(())
    }

    async fn workspace_status(&self, workspace_path: &Path) -> Result<CubeWorkspaceStatus> {
        Ok(CubeWorkspaceStatus::builder()
            .workspace_id("test-workspace-001")
            .workspace_path(workspace_path.to_path_buf())
            .state("leased")
            .lease_id("test-lease-1")
            .holder("boss/0")
            .task("test task")
            .leased_at_epoch_s(1_700_000_000)
            .lease_expires_at_epoch_s(1_700_001_800)
            .build())
    }

    async fn heartbeat_lease(&self, _lease_id: &str, _ttl_seconds: Option<u64>) -> Result<()> {
        Ok(())
    }

    async fn force_release_lease(&self, _lease_id: &str, _reason: Option<&str>) -> Result<()> {
        Ok(())
    }

    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        Ok(vec![])
    }

    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        Ok(vec![])
    }

    async fn positioned_parent(&self, _workspace: &Path) -> Result<String> {
        Ok("test-positioned-parent".to_owned())
    }

    async fn create_execution_bookmark(
        &self,
        workspace: &Path,
        execution_id: &str,
        _predecessor: Option<&ExecutionBookmark>,
        _inherited_base: Option<&str>,
    ) -> Result<ExecutionBookmark> {
        Ok(ExecutionBookmark {
            execution_id: execution_id.to_owned(),
            repo_path: workspace.to_path_buf(),
            host_id: "local".to_owned(),
            base_commit: None,
            pr_head_before: None,
        })
    }
}

#[async_trait]
impl ExecutionRunner for AlwaysSucceedsRunner {
    async fn run_execution(
        &self,
        _worker_id: &str,
        execution: &WorkExecution,
        _work_item: &WorkItem,
        _workspace_path: &Path,
        _cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        Ok(RunOutcome {
            wait_state: RunWaitState::WorkerPaneAlive,
            result_summary: Some(format!("test run finished for {}", execution.id)),
            attention: None,
            slot_id: None,
            spawn_config: None,
        })
    }
}
