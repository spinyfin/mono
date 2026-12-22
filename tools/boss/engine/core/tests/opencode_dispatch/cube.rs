use std::path::{Path, PathBuf};

use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use boss_engine_recovery::execution_bookmark::{self, ExecutionBookmark, LocalJj};
use boss_execution_contracts::CubeClient;
use boss_host_execution::types::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};

/// A single temporary checkout, never the host's Cube registry or network.
pub struct TemporaryWorkspace(pub PathBuf);

#[async_trait]
impl CubeClient for TemporaryWorkspace {
    async fn ensure_repo(&self, origin: &str) -> Result<CubeRepoHandle> {
        ensure!(origin == "https://example.invalid/opencode-fixture.git");
        Ok(CubeRepoHandle {
            repo_id: "fixture".into(),
        })
    }

    async fn lease_workspace(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        Ok(CubeWorkspaceLease {
            lease_id: "fixture-lease".into(),
            workspace_id: "fixture-workspace".into(),
            workspace_path: self.0.clone(),
            dirty_verified: None,
        })
    }

    async fn create_change(&self, workspace: &Path, _: &str) -> Result<CubeChangeHandle> {
        ensure!(workspace == self.0);
        Ok(CubeChangeHandle {
            change_id: "fixture-change".into(),
        })
    }

    async fn create_execution_bookmark(
        &self,
        workspace: &Path,
        execution: &str,
        predecessor: Option<&ExecutionBookmark>,
        base: Option<&str>,
    ) -> Result<ExecutionBookmark> {
        execution_bookmark::create_from(&LocalJj, workspace, execution, "local", predecessor, base).await
    }

    async fn goto_workspace(&self, _: &Path, _: u64) -> Result<()> {
        bail!("no remote PR in this fixture")
    }
    async fn release_workspace(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn heartbeat_lease(&self, _: &str, _: Option<u64>) -> Result<()> {
        Ok(())
    }
    async fn force_release_lease(&self, _: &str, _: Option<&str>) -> Result<()> {
        Ok(())
    }
    async fn workspace_status(&self, _: &Path) -> Result<CubeWorkspaceStatus> {
        Ok(CubeWorkspaceStatus::builder()
            .workspace_id("fixture-workspace")
            .workspace_path(self.0.clone())
            .state("leased")
            .lease_id("fixture-lease")
            .build())
    }
    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        Ok(vec![])
    }
    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        Ok(vec![])
    }
}
