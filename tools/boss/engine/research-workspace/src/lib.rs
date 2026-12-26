//! Lifecycle of the Cube workspaces leased for coordinator research subagents.
//!
//! Running `cube workspace lease` directly inside a Codex coordinator or
//! research child hits the managed profile's credential denies (`~/.ssh`),
//! which Codex enforces even for approved escalations. The engine therefore
//! leases, positions and releases these workspaces itself.
//!
//! Every lease handed out here is recorded before it is used and forgotten only
//! after Cube confirms its release, so a failed cleanup can be retried. Leases
//! belonging to worker executions are never exposed or released.
//!
//! The caller decides who may ask and whether leasing is enabled.

mod repo;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use boss_execution_contracts::CubeClient;
use boss_protocol::ResearchWorkspaceOutcome;
use tokio::sync::Mutex;

/// Persistence and ownership facts the lifecycle needs from the engine.
pub trait ResearchLeaseStore: Send + Sync {
    /// The serialized research-lease record, if one was ever saved.
    fn load_record(&self) -> anyhow::Result<Option<String>>;
    /// Replace the serialized research-lease record.
    fn save_record(&self, record: &str) -> anyhow::Result<()>;
    /// Lease id to execution id for every lease held by a worker execution.
    fn worker_leases(&self) -> anyhow::Result<HashMap<String, String>>;
}

/// Lease id to the coordinator instance that asked for it.
type OwnedLeases = BTreeMap<String, Option<String>>;

/// What to check out in a freshly leased workspace.
enum Position<'a> {
    Main,
    Pr(u64),
    Revision(&'a str),
}

pub struct ResearchWorkspaces<'a> {
    cube: &'a Arc<dyn CubeClient>,
    store: &'a dyn ResearchLeaseStore,
    record_lock: &'a Mutex<()>,
}

impl<'a> ResearchWorkspaces<'a> {
    /// `record_lock` must be shared by every instance over the same `store`. It
    /// covers record updates only and is never held across a Cube call.
    pub fn new(cube: &'a Arc<dyn CubeClient>, store: &'a dyn ResearchLeaseStore, record_lock: &'a Mutex<()>) -> Self {
        Self {
            cube,
            store,
            record_lock,
        }
    }

    pub async fn lease(
        &self,
        owner: Option<String>,
        repo: &str,
        task: &str,
        pr: Option<u64>,
        revision: Option<&str>,
    ) -> Result<ResearchWorkspaceOutcome, String> {
        let repo = repo.trim();
        if repo.is_empty() {
            return Err("repository must not be empty".to_owned());
        }
        let task = task.trim();
        if task.is_empty() {
            return Err("task summary must not be empty".to_owned());
        }
        let position = match (pr, revision.map(str::trim)) {
            (Some(_), Some(_)) => return Err("--pr and --revision are mutually exclusive".to_owned()),
            (_, Some("")) => return Err("revision must not be empty".to_owned()),
            (Some(number), None) => Position::Pr(number),
            (None, Some(sha)) => Position::Revision(sha),
            (None, None) => Position::Main,
        };

        let repo_id = repo::resolve_repo_id(self.cube, repo)
            .await
            .map_err(|err| format!("cube repository resolution failed for {repo}: {err:#}"))?;
        let lease = self
            .cube
            .lease_workspace(&repo_id, &format!("coordinator research: {task}"), None, false, &[])
            .await
            .map_err(|err| format!("cube workspace lease failed for {repo_id}: {err:#}"))?;
        let lease_id = lease.lease_id.as_str();

        // Without the worker-lease map this lease may be a worker's, so it is
        // neither exposed nor released.
        let worker_leases = self.store.worker_leases().map_err(|err| {
            tracing::error!(%lease_id, ?err, "research workspace: worker leases unreadable; lease left held");
            format!(
                "failed to inspect active worker leases: {err:#}; lease {lease_id} was neither exposed nor released \
                 because its ownership cannot be determined"
            )
        })?;
        if let Some(exec_id) = worker_leases.get(lease_id) {
            return Err(format!(
                "cube returned lease {lease_id} already bound to worker execution {exec_id}; refusing to expose worker lease"
            ));
        }

        let recorded = self
            .update_record(|owned| {
                owned.insert(lease_id.to_owned(), owner);
            })
            .await;
        if let Err(err) = recorded {
            return Err(match self.cube.release_workspace(lease_id).await {
                Ok(()) => format!("{err}; released lease {lease_id}"),
                Err(release_err) => {
                    tracing::error!(%lease_id, ?release_err, "research workspace: unrecorded lease release failed");
                    format!(
                        "{err}; releasing lease {lease_id} also failed: {release_err:#}. The lease is not recorded, \
                         so release it with cube directly"
                    )
                }
            });
        }

        let positioned = match position {
            Position::Main => Ok(()),
            Position::Pr(number) => self
                .cube
                .goto_workspace(&lease.workspace_path, number)
                .await
                .map_err(|err| format!("failed to position workspace on PR #{number}: {err:#}")),
            Position::Revision(sha) => self
                .cube
                .goto_workspace_revision(&lease.workspace_path, sha)
                .await
                .map_err(|err| format!("failed to position workspace on revision {sha}: {err:#}")),
        };
        if let Err(err) = positioned {
            return Err(match self.release_and_forget(lease_id).await {
                Ok(()) => format!("{err}; released lease {lease_id}"),
                Err(cleanup) => {
                    tracing::error!(%lease_id, %cleanup, "research workspace: cleanup after positioning failed");
                    format!(
                        "{err}; cleanup of lease {lease_id} failed: {cleanup}. Retry with \
                         `bossctl workspace release --lease {lease_id}`"
                    )
                }
            });
        }

        Ok(ResearchWorkspaceOutcome::Leased {
            lease_id: lease.lease_id.clone(),
            repo_id,
            workspace_id: lease.workspace_id,
            workspace_path: lease.workspace_path.display().to_string(),
        })
    }

    /// Release a recorded research lease on behalf of `caller`.
    pub async fn release(&self, caller: Option<&str>, lease_id: &str) -> Result<ResearchWorkspaceOutcome, String> {
        let lease_id = lease_id.trim();
        if lease_id.is_empty() {
            return Err("lease id must not be empty".to_owned());
        }
        if let Some(exec_id) = self
            .store
            .worker_leases()
            .map_err(|err| format!("failed to inspect active worker leases: {err:#}"))?
            .get(lease_id)
        {
            return Err(format!(
                "refusing to release lease {lease_id}: owned by worker execution {exec_id}"
            ));
        }
        {
            let _guard = self.record_lock.lock().await;
            let owned = self.load()?;
            let Some(recorded_owner) = owned.get(lease_id) else {
                return Err(format!(
                    "refusing to release unowned lease {lease_id}: only research leases acquired via \
                     `bossctl workspace lease` may be released"
                ));
            };
            if let (Some(owner), Some(caller)) = (recorded_owner.as_deref(), caller)
                && owner != caller
            {
                return Err(format!(
                    "refusing to release lease {lease_id}: owned by coordinator instance {owner}"
                ));
            }
        }
        self.release_and_forget(lease_id).await?;
        Ok(ResearchWorkspaceOutcome::Released {
            lease_id: lease_id.to_owned(),
        })
    }

    /// Release through Cube and drop the record only once Cube confirms it.
    async fn release_and_forget(&self, lease_id: &str) -> Result<(), String> {
        self.cube
            .release_workspace(lease_id)
            .await
            .map_err(|err| format!("cube workspace release failed for {lease_id}: {err:#}"))?;
        self.update_record(|owned| {
            owned.remove(lease_id);
        })
        .await
    }

    async fn update_record(&self, change: impl FnOnce(&mut OwnedLeases)) -> Result<(), String> {
        let _guard = self.record_lock.lock().await;
        let mut owned = self.load()?;
        change(&mut owned);
        let serialized = serde_json::to_string(&owned)
            .map_err(|err| format!("failed to serialize research workspace metadata: {err}"))?;
        self.store
            .save_record(&serialized)
            .map_err(|err| format!("failed to persist research workspace metadata: {err:#}"))
    }

    fn load(&self) -> Result<OwnedLeases, String> {
        let record = self
            .store
            .load_record()
            .map_err(|err| format!("failed to read research workspace metadata: {err:#}"))?;
        match record.as_deref().map(str::trim) {
            None | Some("") => Ok(OwnedLeases::new()),
            Some(raw) => {
                serde_json::from_str(raw).map_err(|err| format!("failed to parse research workspace metadata: {err}"))
            }
        }
    }
}

#[cfg(test)]
mod tests;
