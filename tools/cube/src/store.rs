use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::app::CubeError;
use crate::metadata::{ChangeRecord, RepoRecord, WorkspaceCandidate, WorkspaceHealth, WorkspaceRecord, WorkspaceState};
use crate::paths::database_path;

mod catchup;
pub use catchup::{IdleCatchupCandidate, WorkspaceCatchupRetry, WorkspaceProbeBackoff};

pub struct Store {
    connection: Connection,
}

/// Effective display state of a workspace: combines lease state with health.
/// Used by `cube workspace list --state` to filter on composite status strings
/// that include health info (e.g. `free-dirty`, `free-conflicted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveState {
    /// state=free, health_status IS NULL or 'clean'
    Free,
    /// state=free, health_status='dirty'
    FreeDirty,
    /// state=free, health_status='conflicted'
    FreeConflicted,
    /// state=free, health_status='quarantined'. Durably excluded from lease
    /// candidate discovery (see [`WorkspaceHealth::Quarantined`]); surfaced
    /// as its own filter so `cube workspace list --state free-quarantined`
    /// can find rows that need an operator's `force-release` decision.
    FreeQuarantined,
    /// state=leased
    Leased,
}

impl EffectiveState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::FreeDirty => "free-dirty",
            Self::FreeConflicted => "free-conflicted",
            Self::FreeQuarantined => "free-quarantined",
            Self::Leased => "leased",
        }
    }
}

impl std::str::FromStr for EffectiveState {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "free" => Ok(Self::Free),
            "free-dirty" => Ok(Self::FreeDirty),
            "free-conflicted" => Ok(Self::FreeConflicted),
            "free-quarantined" => Ok(Self::FreeQuarantined),
            "leased" => Ok(Self::Leased),
            _ => Err(()),
        }
    }
}

#[derive(Default, Debug)]
pub struct WorkspaceListFilter<'a> {
    pub repo: Option<&'a str>,
    pub workspace_id: Option<&'a str>,
    /// Filter by effective state (combines lease state + health). When set,
    /// `state` is ignored.
    pub effective_state: Option<EffectiveState>,
    pub holder_pattern: Option<&'a str>,
    /// Leave out workspaces carrying a cleanup mark (running or failed). The
    /// lease path sets it: a marked workspace is not claimable, so it must not
    /// be a candidate in the first place.
    pub exclude_cleanup_marked: bool,
}

/// One row swept by [`Store::expire_stale_leases`]. The lease handler
/// needs the original holder/task/lease_id so it can write an audit
/// trail for the timeline ("`lease.expired_reclaimed`") and tell the
/// reset path that the workspace it just claimed used to belong to
/// someone — so destructive `jj new <main>` should be guarded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExpiredLease {
    pub workspace_id: String,
    pub lease_id: String,
    pub holder: Option<String>,
    pub task: Option<String>,
    pub leased_at_epoch_s: Option<i64>,
    pub lease_expires_at_epoch_s: Option<i64>,
}

impl Store {
    pub fn open_default() -> Result<Self, CubeError> {
        let path = database_path()?;
        Self::open_at(path)
    }

    pub fn open_at(path: impl AsRef<Path>) -> Result<Self, CubeError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| CubeError::StateDbIo {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }

        let mut connection = Connection::open(path).map_err(CubeError::Storage)?;
        // Wait up to 5 s when another connection holds the write lock instead
        // of immediately returning SQLITE_BUSY (default busy timeout is 0 ms).
        // This hardens the real lease path against transient contention from
        // the background GC thread that opens a second connection during lease.
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(CubeError::Storage)?;
        // WAL mode lets readers and the background GC writer proceed concurrently;
        // only concurrent writers need to serialize (serialised by busy_timeout).
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(CubeError::Storage)?;
        // Our write transactions read-then-write (e.g. SELECT a free workspace,
        // then UPDATE it). Under the default DEFERRED behavior the read only
        // takes a read snapshot; if another connection commits a write before
        // this transaction's own write statement runs, SQLite can't upgrade
        // the snapshot and returns SQLITE_BUSY_SNAPSHOT immediately — a hard
        // failure that busy_timeout does NOT retry (retrying the same
        // statement can't fix a stale snapshot). IMMEDIATE acquires the write
        // lock at BEGIN, before any read runs, so contention instead shows up
        // as an ordinary SQLITE_BUSY wait that busy_timeout does retry.
        connection.set_transaction_behavior(TransactionBehavior::Immediate);
        let store = Self { connection };
        store.migrate()?;
        Ok(store)
    }

    pub fn upsert_repo(&self, config: &RepoRecord) -> Result<RepoRecord, CubeError> {
        self.connection
            .execute(
                r#"
                INSERT INTO repos (
                    repo,
                    origin,
                    main_branch,
                    workspace_root,
                    workspace_prefix,
                    source_path,
                    clone_command
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(repo) DO UPDATE SET
                    origin = excluded.origin,
                    main_branch = excluded.main_branch,
                    workspace_root = excluded.workspace_root,
                    workspace_prefix = excluded.workspace_prefix,
                    source_path = excluded.source_path,
                    clone_command = excluded.clone_command
                "#,
                params![
                    config.repo,
                    config.origin,
                    config.main_branch,
                    config.workspace_root.display().to_string(),
                    config.workspace_prefix,
                    config.source.as_ref().map(|path| path_to_string(path)),
                    config.clone_command,
                ],
            )
            .map_err(CubeError::Storage)?;

        self.get_repo(&config.repo)?
            .ok_or_else(|| CubeError::RepoNotFound(config.repo.clone()))
    }

    pub fn get_repo(&self, repo: &str) -> Result<Option<RepoRecord>, CubeError> {
        self.connection
            .query_row(
                r#"
                SELECT repo, origin, main_branch, workspace_root, workspace_prefix, source_path, clone_command
                FROM repos
                WHERE repo = ?1
                "#,
                params![repo],
                row_to_repo_record,
            )
            .optional()
            .map_err(CubeError::Storage)
    }

    pub fn get_repo_by_origin(&self, origin: &str) -> Result<Option<RepoRecord>, CubeError> {
        self.connection
            .query_row(
                r#"
                SELECT repo, origin, main_branch, workspace_root, workspace_prefix, source_path, clone_command
                FROM repos
                WHERE origin = ?1
                ORDER BY repo
                LIMIT 1
                "#,
                params![origin],
                row_to_repo_record,
            )
            .optional()
            .map_err(CubeError::Storage)
    }

    pub fn list_repos(&self) -> Result<Vec<RepoRecord>, CubeError> {
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT repo, origin, main_branch, workspace_root, workspace_prefix, source_path, clone_command
                FROM repos
                ORDER BY repo
                "#,
            )
            .map_err(CubeError::Storage)?;
        let rows = statement
            .query_map([], row_to_repo_record)
            .map_err(CubeError::Storage)?;

        rows.collect::<Result<Vec<_>, _>>().map_err(CubeError::Storage)
    }

    pub fn list_workspaces_filtered(
        &self,
        filter: &WorkspaceListFilter<'_>,
    ) -> Result<Vec<WorkspaceRecord>, CubeError> {
        let mut sql = String::from(
            r#"
            SELECT
                repo,
                workspace_id,
                workspace_path,
                state,
                lease_id,
                holder,
                task,
                leased_at_epoch_s,
                lease_expires_at_epoch_s,
                head_commit,
                last_release_reason,
                health_status,
                unhealthy_since_epoch_s,
                last_holder,
                last_task,
                last_activity_at_epoch_s,
                lease_generation,
                probe_failures,
                probe_backoff_until_epoch_s
            FROM workspaces
            WHERE 1=1
            "#,
        );
        let mut bound: Vec<String> = Vec::new();
        if let Some(repo) = filter.repo {
            sql.push_str(" AND repo = ?");
            bound.push(repo.to_string());
        }
        if let Some(workspace_id) = filter.workspace_id {
            sql.push_str(" AND workspace_id = ?");
            bound.push(workspace_id.to_string());
        }
        if let Some(effective) = filter.effective_state {
            match effective {
                EffectiveState::Free => {
                    sql.push_str(" AND state = ? AND (health_status IS NULL OR health_status = 'clean')");
                    bound.push(WorkspaceState::Free.as_str().to_string());
                }
                EffectiveState::FreeDirty => {
                    sql.push_str(" AND state = ? AND health_status = 'dirty'");
                    bound.push(WorkspaceState::Free.as_str().to_string());
                }
                EffectiveState::FreeConflicted => {
                    sql.push_str(" AND state = ? AND health_status = 'conflicted'");
                    bound.push(WorkspaceState::Free.as_str().to_string());
                }
                EffectiveState::FreeQuarantined => {
                    sql.push_str(" AND state = ? AND health_status = 'quarantined'");
                    bound.push(WorkspaceState::Free.as_str().to_string());
                }
                EffectiveState::Leased => {
                    sql.push_str(" AND state = ?");
                    bound.push(WorkspaceState::Leased.as_str().to_string());
                }
            }
        }
        if filter.exclude_cleanup_marked {
            sql.push_str(" AND cleanup_status IS NULL");
        }
        if let Some(holder_pattern) = filter.holder_pattern {
            sql.push_str(" AND holder GLOB ?");
            bound.push(holder_pattern.to_string());
        }
        sql.push_str(" ORDER BY repo, workspace_id");

        let mut statement = self.connection.prepare(&sql).map_err(CubeError::Storage)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(bound.iter()), row_to_workspace_record)
            .map_err(CubeError::Storage)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(CubeError::Storage)
    }

    pub fn list_workspaces(&self, repo: &str) -> Result<Vec<WorkspaceRecord>, CubeError> {
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    workspace_path,
                    state,
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    head_commit,
                    last_release_reason,
                    health_status,
                    unhealthy_since_epoch_s,
                    last_holder,
                    last_task,
                    last_activity_at_epoch_s,
                    lease_generation,
                    probe_failures,
                    probe_backoff_until_epoch_s
                FROM workspaces
                WHERE repo = ?1
                ORDER BY workspace_id
                "#,
            )
            .map_err(CubeError::Storage)?;
        let rows = statement
            .query_map(params![repo], row_to_workspace_record)
            .map_err(CubeError::Storage)?;

        rows.collect::<Result<Vec<_>, _>>().map_err(CubeError::Storage)
    }

    pub fn sync_workspaces(&mut self, repo: &str, candidates: &[WorkspaceCandidate]) -> Result<(), CubeError> {
        let transaction = self.connection.transaction().map_err(CubeError::Storage)?;
        let candidate_ids = candidates
            .iter()
            .map(|candidate| candidate.workspace_id.as_str())
            .collect::<Vec<_>>();
        for candidate in candidates {
            transaction
                .execute(
                    r#"
                    INSERT INTO workspaces (
                        repo,
                        workspace_id,
                        workspace_path,
                        state
                    ) VALUES (?1, ?2, ?3, ?4)
                    ON CONFLICT(repo, workspace_id) DO UPDATE SET
                        workspace_path = excluded.workspace_path
                    "#,
                    params![
                        repo,
                        candidate.workspace_id,
                        candidate.workspace_path.display().to_string(),
                        WorkspaceState::Free.as_str(),
                    ],
                )
                .map_err(CubeError::Storage)?;
        }

        let mut statement = transaction
            .prepare(
                r#"
                SELECT workspace_id
                FROM workspaces
                WHERE repo = ?1 AND state = ?2
                "#,
            )
            .map_err(CubeError::Storage)?;
        let existing = statement
            .query_map(params![repo, WorkspaceState::Free.as_str()], |row| {
                row.get::<_, String>(0)
            })
            .map_err(CubeError::Storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(CubeError::Storage)?;
        drop(statement);

        for workspace_id in existing {
            if candidate_ids.iter().any(|candidate_id| *candidate_id == workspace_id) {
                continue;
            }
            transaction
                .execute(
                    r#"
                    DELETE FROM workspaces
                    WHERE repo = ?1 AND workspace_id = ?2 AND state = ?3
                    "#,
                    params![repo, workspace_id, WorkspaceState::Free.as_str()],
                )
                .map_err(CubeError::Storage)?;
        }
        transaction.commit().map_err(CubeError::Storage)
    }

    // All parameters are required, distinct fields for a single atomic DB
    // claim; collapsing them into a struct would just move the names one
    // level up without reducing call-site complexity.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_workspace(
        &mut self,
        repo: &str,
        holder: &str,
        task: &str,
        lease_id: &str,
        leased_at_epoch_s: i64,
        lease_expires_at_epoch_s: Option<i64>,
        prefer: Option<&str>,
    ) -> Result<Option<WorkspaceRecord>, CubeError> {
        let transaction = self.connection.transaction().map_err(CubeError::Storage)?;
        let candidate = if let Some(preferred_id) = prefer {
            let preferred = transaction
                .query_row(
                    r#"
                    SELECT workspace_id, workspace_path
                    FROM workspaces
                    WHERE repo = ?1 AND workspace_id = ?2 AND state = ?3 AND cleanup_status IS NULL
                    "#,
                    params![repo, preferred_id, WorkspaceState::Free.as_str()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(CubeError::Storage)?;
            if preferred.is_some() {
                preferred
            } else {
                transaction
                    .query_row(
                        r#"
                        SELECT workspace_id, workspace_path
                        FROM workspaces
                        WHERE repo = ?1 AND state = ?2 AND cleanup_status IS NULL
                        ORDER BY workspace_id
                        LIMIT 1
                        "#,
                        params![repo, WorkspaceState::Free.as_str()],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()
                    .map_err(CubeError::Storage)?
            }
        } else {
            transaction
                .query_row(
                    r#"
                    SELECT workspace_id, workspace_path
                    FROM workspaces
                    WHERE repo = ?1 AND state = ?2 AND cleanup_status IS NULL
                    ORDER BY workspace_id
                    LIMIT 1
                    "#,
                    params![repo, WorkspaceState::Free.as_str()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(CubeError::Storage)?
        };

        let Some((workspace_id, workspace_path)) = candidate else {
            transaction.rollback().map_err(CubeError::Storage)?;
            return Ok(None);
        };

        let generation = next_lease_generation(&transaction, repo)?;
        transaction
            .execute(
                r#"
                UPDATE workspaces
                SET
                    state = ?1,
                    lease_id = ?2,
                    holder = ?3,
                    task = ?4,
                    leased_at_epoch_s = ?5,
                    lease_expires_at_epoch_s = ?6,
                    head_commit = NULL,
                    last_release_reason = NULL,
                    health_status = NULL,
                    unhealthy_since_epoch_s = NULL,
                    probe_failed_since_epoch_s = NULL,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    last_catchup_at_epoch_s = NULL,
                    last_catchup_op_head = NULL,
                    last_activity_at_epoch_s = ?5,
                    lease_generation = ?10,
                    probe_failures = 0
                WHERE repo = ?7 AND workspace_id = ?8 AND state = ?9 AND cleanup_status IS NULL
                "#,
                params![
                    WorkspaceState::Leased.as_str(),
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    repo,
                    workspace_id,
                    WorkspaceState::Free.as_str(),
                    generation,
                ],
            )
            .map_err(CubeError::Storage)?;

        let claimed = transaction
            .query_row(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    workspace_path,
                    state,
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    head_commit,
                    last_release_reason,
                    health_status,
                    unhealthy_since_epoch_s,
                    last_holder,
                    last_task,
                    last_activity_at_epoch_s,
                    lease_generation,
                    probe_failures,
                    probe_backoff_until_epoch_s
                FROM workspaces
                WHERE repo = ?1 AND workspace_id = ?2
                "#,
                params![repo, workspace_id],
                row_to_workspace_record,
            )
            .map_err(CubeError::Storage)?;
        transaction.commit().map_err(CubeError::Storage)?;

        debug_assert_eq!(claimed.workspace_path, Path::new(&workspace_path));
        Ok(Some(claimed))
    }

    pub fn update_workspace_head_commit(&self, lease_id: &str, head_commit: Option<&str>) -> Result<(), CubeError> {
        self.connection
            .execute(
                r#"
                UPDATE workspaces
                SET head_commit = ?2
                WHERE lease_id = ?1
                "#,
                params![lease_id, head_commit],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Persist the health status of a free workspace so `cube workspace list`
    /// can surface it without re-running `jj status` on every workspace.
    /// Only updates free workspaces (leased workspaces have no meaningful
    /// health status until they are released).
    ///
    /// When transitioning to `dirty` or `conflicted`, `unhealthy_since_epoch_s`
    /// is set to the current time on the first unhealthy transition and kept
    /// unchanged on subsequent unhealthy transitions (dirty→conflicted or vice
    /// versa). This preserves the original clock so pool GC can measure the
    /// total unhealthy age accurately. Transitioning to `clean` clears it.
    pub fn update_workspace_health(
        &self,
        repo: &str,
        workspace_id: &str,
        health: WorkspaceHealth,
    ) -> Result<(), CubeError> {
        self.connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    health_status = ?3,
                    -- `quarantined` is stamped alongside the other unhealthy
                    -- states so the aged-unhealthy GC can age it out; only
                    -- `clean` clears the timestamp. `Store::quarantine_workspace`
                    -- stamps it the same way.
                    unhealthy_since_epoch_s = CASE
                        WHEN ?3 IN ('dirty', 'conflicted', 'quarantined')
                            THEN COALESCE(unhealthy_since_epoch_s, unixepoch())
                        ELSE NULL
                    END,
                    -- A successful health verdict means `jj status` completed.
                    probe_failed_since_epoch_s = NULL,
                    probe_failures = 0,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?4
                "#,
                params![repo, workspace_id, health.as_str(), WorkspaceState::Free.as_str(),],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Record a lease-time health probe failure (timeout or error) on a free
    /// workspace, incrementing its consecutive failure count and setting its
    /// backoff deadline via `backoff_secs_for_count`.
    ///
    /// Returns `Ok(Some((probe_failures, backoff_until_epoch_s)))` if the row
    /// was free and updated, or `Ok(None)` if no matching free row exists.
    pub fn record_workspace_probe_backoff(
        &self,
        repo: &str,
        workspace_id: &str,
        now_epoch_s: i64,
        backoff_secs_for_count: fn(u32) -> i64,
    ) -> Result<Option<(u32, i64)>, CubeError> {
        let transaction = self.connection.unchecked_transaction().map_err(CubeError::Storage)?;
        let current: Option<u32> = transaction
            .query_row(
                "SELECT probe_failures FROM workspaces WHERE repo = ?1 AND workspace_id = ?2 AND state = ?3",
                params![repo, workspace_id, WorkspaceState::Free.as_str()],
                |row| row.get::<_, i64>(0).map(|v| v.max(0) as u32),
            )
            .optional()
            .map_err(CubeError::Storage)?;
        let Some(current) = current else {
            transaction.rollback().map_err(CubeError::Storage)?;
            return Ok(None);
        };
        let next_failures = current.saturating_add(1);
        let backoff_until = now_epoch_s.saturating_add(backoff_secs_for_count(next_failures));
        transaction
            .execute(
                r#"
                UPDATE workspaces
                SET
                    probe_failures = ?3,
                    probe_backoff_until_epoch_s = MAX(COALESCE(probe_backoff_until_epoch_s, 0), ?4)
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?5
                "#,
                params![
                    repo,
                    workspace_id,
                    i64::from(next_failures),
                    backoff_until,
                    WorkspaceState::Free.as_str(),
                ],
            )
            .map_err(CubeError::Storage)?;
        transaction.commit().map_err(CubeError::Storage)?;
        Ok(Some((next_failures, backoff_until)))
    }

    /// Directly override a workspace's probe-failure backoff fields in tests.
    #[cfg(test)]
    pub fn set_workspace_probe_backoff(
        &self,
        repo: &str,
        workspace_id: &str,
        probe_failures: u32,
        probe_backoff_until_epoch_s: Option<i64>,
    ) -> Result<(), CubeError> {
        self.connection
            .execute(
                "UPDATE workspaces SET probe_failures = ?3, probe_backoff_until_epoch_s = ?4 \
                 WHERE repo = ?1 AND workspace_id = ?2",
                params![
                    repo,
                    workspace_id,
                    i64::from(probe_failures),
                    probe_backoff_until_epoch_s
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Directly override a workspace's `unhealthy_since_epoch_s` timestamp.
    /// Only used in tests to simulate an aged-unhealthy workspace without waiting.
    #[cfg(test)]
    pub fn set_workspace_unhealthy_since(&self, repo: &str, workspace_id: &str, epoch_s: i64) -> Result<(), CubeError> {
        self.connection
            .execute(
                "UPDATE workspaces SET unhealthy_since_epoch_s = ?3 WHERE repo = ?1 AND workspace_id = ?2",
                params![repo, workspace_id, epoch_s],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Directly override a workspace's `last_activity_at_epoch_s` timestamp.
    /// Only used in tests to order free workspaces by idle time without
    /// waiting.
    #[cfg(test)]
    pub fn set_workspace_last_activity(&self, repo: &str, workspace_id: &str, epoch_s: i64) -> Result<(), CubeError> {
        self.connection
            .execute(
                "UPDATE workspaces SET last_activity_at_epoch_s = ?3 WHERE repo = ?1 AND workspace_id = ?2",
                params![repo, workspace_id, epoch_s],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Stamp the first consecutive health-probe failure on a free workspace.
    /// Subsequent failures keep the original clock (`COALESCE`).
    pub fn record_workspace_probe_failure(
        &self,
        repo: &str,
        workspace_id: &str,
        now_epoch_s: i64,
    ) -> Result<(), CubeError> {
        self.connection
            .execute(
                r#"
                UPDATE workspaces
                SET probe_failed_since_epoch_s = COALESCE(probe_failed_since_epoch_s, ?3)
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?4
                "#,
                params![repo, workspace_id, now_epoch_s, WorkspaceState::Free.as_str()],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Clear the probe-failure clock after a successful `jj status` (or any
    /// other path that proved the working copy is inspectable).
    pub fn clear_workspace_probe_failure(&self, repo: &str, workspace_id: &str) -> Result<(), CubeError> {
        self.connection
            .execute(
                "UPDATE workspaces SET probe_failed_since_epoch_s = NULL WHERE repo = ?1 AND workspace_id = ?2",
                params![repo, workspace_id],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// `(repo, workspace_id) → first consecutive probe-failure epoch` for every
    /// free workspace that currently has a stamp. One query for a prune pass.
    pub fn probe_failed_since_by_workspace(&self) -> Result<HashMap<(String, String), i64>, CubeError> {
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT repo, workspace_id, probe_failed_since_epoch_s
                FROM workspaces
                WHERE state = ?1 AND probe_failed_since_epoch_s IS NOT NULL
                "#,
            )
            .map_err(CubeError::Storage)?;
        let rows = statement
            .query_map(params![WorkspaceState::Free.as_str()], |row| {
                Ok((
                    (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(CubeError::Storage)?;
        rows.collect::<Result<HashMap<_, _>, _>>().map_err(CubeError::Storage)
    }

    /// Directly override `probe_failed_since_epoch_s`. Tests only.
    #[cfg(test)]
    pub fn set_workspace_probe_failed_since(
        &self,
        repo: &str,
        workspace_id: &str,
        epoch_s: i64,
    ) -> Result<(), CubeError> {
        self.connection
            .execute(
                "UPDATE workspaces SET probe_failed_since_epoch_s = ?3 WHERE repo = ?1 AND workspace_id = ?2",
                params![repo, workspace_id, epoch_s],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Mark a workspace's health as clean after pool GC has reset it.
    /// Clears both `health_status` and `unhealthy_since_epoch_s`, but only
    /// if the workspace is still free — if it was claimed mid-pass, this
    /// is a no-op (returns `false`). Returns `true` when the row was updated.
    pub fn gc_clear_workspace_unhealthy_state(&self, repo: &str, workspace_id: &str) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    health_status = NULL,
                    unhealthy_since_epoch_s = NULL,
                    probe_failed_since_epoch_s = NULL,
                    probe_failures = 0,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    last_catchup_at_epoch_s = NULL,
                    last_catchup_op_head = NULL
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?3
                "#,
                params![repo, workspace_id, WorkspaceState::Free.as_str()],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Put a free workspace back to the cached unhealthy state it held before
    /// a lease-time reclaim cleared it, clock included.
    ///
    /// The reclaim clears health when it hands a workspace to a lease; if that
    /// lease then fails before the workspace is reset, the row is still
    /// exactly as unhealthy as it was, and a NULL verdict would have the next
    /// lease re-probe and re-salvage it. Only touches a row that is free.
    pub fn restore_workspace_unhealthy_state(
        &self,
        repo: &str,
        workspace_id: &str,
        health: WorkspaceHealth,
        unhealthy_since_epoch_s: Option<i64>,
    ) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    health_status = ?3,
                    unhealthy_since_epoch_s = ?4
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?5
                "#,
                params![
                    repo,
                    workspace_id,
                    health.as_str(),
                    unhealthy_since_epoch_s,
                    WorkspaceState::Free.as_str()
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Claim a specific workspace by `workspace_id`, atomically transitioning
    /// it from `free` to `leased`. Returns `None` if the workspace is not
    /// currently free (e.g., already leased or doesn't exist). Unlike
    /// `claim_workspace`, there is no fallback — the named workspace must be
    /// free or the call returns `None`.
    // All parameters are required, distinct fields for a single atomic DB
    // claim; collapsing them into a struct would just move the names one
    // level up without reducing call-site complexity.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_specific_workspace(
        &mut self,
        repo: &str,
        workspace_id: &str,
        holder: &str,
        task: &str,
        lease_id: &str,
        leased_at_epoch_s: i64,
        lease_expires_at_epoch_s: Option<i64>,
    ) -> Result<Option<WorkspaceRecord>, CubeError> {
        let transaction = self.connection.transaction().map_err(CubeError::Storage)?;

        let generation = next_lease_generation(&transaction, repo)?;
        let rows_updated = transaction
            .execute(
                r#"
                UPDATE workspaces
                SET
                    state = ?1,
                    lease_id = ?2,
                    holder = ?3,
                    task = ?4,
                    leased_at_epoch_s = ?5,
                    lease_expires_at_epoch_s = ?6,
                    head_commit = NULL,
                    last_release_reason = NULL,
                    health_status = NULL,
                    unhealthy_since_epoch_s = NULL,
                    probe_failed_since_epoch_s = NULL,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    last_catchup_at_epoch_s = NULL,
                    last_catchup_op_head = NULL,
                    last_activity_at_epoch_s = ?5,
                    lease_generation = ?10,
                    probe_failures = 0
                WHERE repo = ?7 AND workspace_id = ?8 AND state = ?9 AND cleanup_status IS NULL
                "#,
                params![
                    WorkspaceState::Leased.as_str(),
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    repo,
                    workspace_id,
                    WorkspaceState::Free.as_str(),
                    generation,
                ],
            )
            .map_err(CubeError::Storage)?;

        if rows_updated == 0 {
            transaction.rollback().map_err(CubeError::Storage)?;
            return Ok(None);
        }

        let claimed = transaction
            .query_row(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    workspace_path,
                    state,
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    head_commit,
                    last_release_reason,
                    health_status,
                    unhealthy_since_epoch_s,
                    last_holder,
                    last_task,
                    last_activity_at_epoch_s,
                    lease_generation,
                    probe_failures,
                    probe_backoff_until_epoch_s
                FROM workspaces
                WHERE repo = ?1 AND workspace_id = ?2
                "#,
                params![repo, workspace_id],
                row_to_workspace_record,
            )
            .map_err(CubeError::Storage)?;
        transaction.commit().map_err(CubeError::Storage)?;
        Ok(Some(claimed))
    }

    pub fn get_workspace_by_path(&self, workspace_path: &Path) -> Result<Option<WorkspaceRecord>, CubeError> {
        self.connection
            .query_row(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    workspace_path,
                    state,
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    head_commit,
                    last_release_reason,
                    health_status,
                    unhealthy_since_epoch_s,
                    last_holder,
                    last_task,
                    last_activity_at_epoch_s,
                    lease_generation,
                    probe_failures,
                    probe_backoff_until_epoch_s
                FROM workspaces
                WHERE workspace_path = ?1
                "#,
                params![workspace_path.display().to_string()],
                row_to_workspace_record,
            )
            .optional()
            .map_err(CubeError::Storage)
    }

    pub fn get_workspace_by_lease(&self, lease_id: &str) -> Result<Option<WorkspaceRecord>, CubeError> {
        self.connection
            .query_row(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    workspace_path,
                    state,
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    head_commit,
                    last_release_reason,
                    health_status,
                    unhealthy_since_epoch_s,
                    last_holder,
                    last_task,
                    last_activity_at_epoch_s,
                    lease_generation,
                    probe_failures,
                    probe_backoff_until_epoch_s
                FROM workspaces
                WHERE lease_id = ?1
                "#,
                params![lease_id],
                row_to_workspace_record,
            )
            .optional()
            .map_err(CubeError::Storage)
    }

    /// Delete a repo pool row. Returns `true` if the row existed and was deleted,
    /// `false` if the repo was not registered (idempotent no-op).
    ///
    /// The existing `ON DELETE CASCADE` foreign keys cascade the deletion to
    /// `workspaces`, `workspace_setup`, and `changes` automatically.
    /// `PRAGMA foreign_keys = ON` is enforced by [`Store::migrate`] on every
    /// connection, so the cascade always fires.
    pub fn delete_repo(&self, repo: &str) -> Result<bool, CubeError> {
        self.reset_store_upkeep(repo)?;
        let count = self
            .connection
            .execute("DELETE FROM repos WHERE repo = ?1", params![repo])
            .map_err(CubeError::Storage)?;
        Ok(count > 0)
    }

    pub(crate) fn reset_store_upkeep(&self, repo: &str) -> Result<(), CubeError> {
        for key in [
            crate::app::store_gc::store_gc_last_at_key(repo),
            crate::app::store_gc::store_gc_outcome_key(repo),
            crate::app::store_gc::store_gc_failures_key(repo),
        ] {
            self.connection
                .execute("DELETE FROM pool_metadata WHERE key = ?1", params![key])
                .map_err(CubeError::Storage)?;
        }
        Ok(())
    }

    pub fn forget_workspace(&self, repo: &str, workspace_id: &str) -> Result<(), CubeError> {
        self.connection
            .execute(
                r#"
                DELETE FROM workspaces
                WHERE repo = ?1 AND workspace_id = ?2
                "#,
                params![repo, workspace_id],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    pub fn release_workspace(
        &self,
        lease_id: &str,
        reason: Option<&str>,
    ) -> Result<Option<WorkspaceRecord>, CubeError> {
        let before = self.get_workspace_by_lease(lease_id)?;
        let Some(record) = before else {
            return Ok(None);
        };
        let now = now_epoch_s();

        self.connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    state = ?2,
                    lease_id = NULL,
                    last_holder = COALESCE(holder, last_holder),
                    last_task = COALESCE(task, last_task),
                    holder = NULL,
                    task = NULL,
                    leased_at_epoch_s = NULL,
                    lease_expires_at_epoch_s = NULL,
                    head_commit = NULL,
                    last_release_reason = ?3,
                    health_status = NULL,
                    unhealthy_since_epoch_s = NULL,
                    probe_failed_since_epoch_s = NULL,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    probe_failures = 0,
                    last_catchup_at_epoch_s = NULL,
                    last_catchup_op_head = NULL,
                    last_activity_at_epoch_s = ?4
                WHERE lease_id = ?1
                "#,
                params![lease_id, WorkspaceState::Free.as_str(), reason, now],
            )
            .map_err(CubeError::Storage)?;

        Ok(Some(WorkspaceRecord {
            state: WorkspaceState::Free,
            lease_id: None,
            last_holder: record.holder.clone().or_else(|| record.last_holder.clone()),
            last_task: record.task.clone().or_else(|| record.last_task.clone()),
            holder: None,
            task: None,
            leased_at_epoch_s: None,
            lease_expires_at_epoch_s: None,
            head_commit: None,
            last_release_reason: reason.map(str::to_string),
            health_status: None,
            unhealthy_since_epoch_s: None,
            last_activity_at_epoch_s: Some(now),
            probe_failures: 0,
            probe_backoff_until_epoch_s: None,
            ..record
        }))
    }

    /// Release a workspace back to `free`, like [`Self::release_workspace`],
    /// but mark it [`WorkspaceHealth::Quarantined`] instead of clearing
    /// health. Used when the dirty-reclaim guard in `reset_workspace_guarded`
    /// refuses to destructively reset a workspace whose `@` still holds a
    /// prior expired-lease holder's committed-but-unpushed work.
    ///
    /// This is deliberately durable, unlike the caller's one-shot
    /// `prior_expired` bookkeeping (which only guards the single lease call
    /// that performed the `expire_stale_leases` sweep): the quarantine
    /// health status persists across this release, so `list_workspaces_filtered`
    /// with `EffectiveState::Free`/`FreeDirty`/`FreeConflicted` never matches
    /// this row again, and no later lease call can select and destructively
    /// reset it. Only [`Self::clear_workspace_quarantine`] (driven by
    /// `cube workspace force-release`) undoes it.
    pub fn quarantine_workspace(&mut self, lease_id: &str, reason: &str) -> Result<Option<WorkspaceRecord>, CubeError> {
        let transaction = self.connection.transaction().map_err(CubeError::Storage)?;
        let target = transaction
            .query_row(
                "SELECT repo, workspace_id FROM workspaces WHERE lease_id = ?1",
                params![lease_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(CubeError::Storage)?;
        let Some((repo, workspace_id)) = target else {
            transaction.rollback().map_err(CubeError::Storage)?;
            return Ok(None);
        };

        transaction
            .execute(
                r#"
                UPDATE workspaces
                SET
                    state = ?2,
                    lease_id = NULL,
                    last_holder = COALESCE(holder, last_holder),
                    last_task = COALESCE(task, last_task),
                    holder = NULL,
                    task = NULL,
                    leased_at_epoch_s = NULL,
                    lease_expires_at_epoch_s = NULL,
                    head_commit = NULL,
                    last_release_reason = ?3,
                    health_status = ?4,
                    unhealthy_since_epoch_s = COALESCE(unhealthy_since_epoch_s, unixepoch()),
                    probe_failed_since_epoch_s = NULL,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    probe_failures = 0,
                    last_catchup_at_epoch_s = NULL,
                    last_catchup_op_head = NULL,
                    last_activity_at_epoch_s = unixepoch()
                WHERE lease_id = ?1
                "#,
                params![
                    lease_id,
                    WorkspaceState::Free.as_str(),
                    reason,
                    WorkspaceHealth::Quarantined.as_str(),
                ],
            )
            .map_err(CubeError::Storage)?;

        let updated = transaction
            .query_row(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    workspace_path,
                    state,
                    lease_id,
                    holder,
                    task,
                    leased_at_epoch_s,
                    lease_expires_at_epoch_s,
                    head_commit,
                    last_release_reason,
                    health_status,
                    unhealthy_since_epoch_s,
                    last_holder,
                    last_task,
                    last_activity_at_epoch_s,
                    lease_generation,
                    probe_failures,
                    probe_backoff_until_epoch_s
                FROM workspaces
                WHERE repo = ?1 AND workspace_id = ?2
                "#,
                params![repo, workspace_id],
                row_to_workspace_record,
            )
            .map_err(CubeError::Storage)?;
        transaction.commit().map_err(CubeError::Storage)?;
        Ok(Some(updated))
    }

    /// Clear a durable dirty-reclaim quarantine, returning the workspace to
    /// plain `free` with no health marker so it re-enters normal lease
    /// candidate discovery. Only updates rows that are `free` AND
    /// `health_status = 'quarantined'` — a no-op (`Ok(false)`) otherwise, so
    /// callers can tell "not quarantined" apart from "not found" and avoid
    /// silently clearing an unrelated dirty/conflicted marker.
    pub fn clear_workspace_quarantine(&self, repo: &str, workspace_id: &str) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    health_status = NULL,
                    unhealthy_since_epoch_s = NULL,
                    probe_failed_since_epoch_s = NULL,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    last_release_reason = 'quarantine-cleared',
                    probe_failures = 0
                WHERE repo = ?1
                  AND workspace_id = ?2
                  AND state = ?3
                  AND health_status = ?4
                  AND cleanup_status IS NULL
                "#,
                params![
                    repo,
                    workspace_id,
                    WorkspaceState::Free.as_str(),
                    WorkspaceHealth::Quarantined.as_str(),
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    pub fn get_workspace_setup_state(
        &self,
        repo: &str,
        workspace_id: &str,
        step_id: &str,
    ) -> Result<Option<WorkspaceSetupState>, CubeError> {
        self.connection
            .query_row(
                r#"
                SELECT repo, workspace_id, step_id, fingerprint, last_run_epoch_s
                FROM workspace_setup
                WHERE repo = ?1 AND workspace_id = ?2 AND step_id = ?3
                "#,
                params![repo, workspace_id, step_id],
                row_to_workspace_setup_state,
            )
            .optional()
            .map_err(CubeError::Storage)
    }

    /// Atomically mark a free workspace as being cleaned, which is also what
    /// keeps it from being leased: every claim query filters on
    /// `cleanup_status IS NULL`, so a lease that arrives mid-cleanup takes a
    /// different workspace (or mints one) and never sees a half-cleaned tree.
    ///
    /// Returns `false` — and changes nothing — when the workspace is not
    /// claimable for cleanup: it is leased, it is unhealthy (a dirty,
    /// conflicted or quarantined workspace holds work a recovery lease must be
    /// able to reclaim), or another cleanup is already running on it. A `failed`
    /// mark is retryable. A `running` mark is only taken over once it is older
    /// than `stale_before_epoch_s`, which is how a cleanup whose process died
    /// is eventually retried rather than withholding the workspace forever.
    pub fn begin_workspace_cleanup(
        &self,
        repo: &str,
        workspace_id: &str,
        now_epoch_s: i64,
        stale_before_epoch_s: i64,
    ) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    cleanup_status = ?3,
                    cleanup_started_at_epoch_s = ?4
                WHERE repo = ?1 AND workspace_id = ?2
                  AND state = ?5
                  AND (health_status IS NULL OR health_status = 'clean')
                  AND (
                      cleanup_status IS NULL
                      OR cleanup_status = ?6
                      OR (cleanup_status = ?3 AND cleanup_started_at_epoch_s <= ?7)
                  )
                "#,
                params![
                    repo,
                    workspace_id,
                    CleanupStatus::Running.as_str(),
                    now_epoch_s,
                    WorkspaceState::Free.as_str(),
                    CleanupStatus::Failed.as_str(),
                    stale_before_epoch_s,
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Reserve a free retained workspace using the lease-exclusion cleanup mark.
    /// A per-workspace retention lock excludes live attempts during stale recovery.
    pub fn begin_retention_cleanup(&self, repo: &str, id: &str, now: i64) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                "UPDATE workspaces SET cleanup_status = 'running', cleanup_started_at_epoch_s = ?3
             WHERE repo = ?1 AND workspace_id = ?2 AND state = 'free'
             AND (cleanup_status IS NULL OR (cleanup_status = 'running' AND cleanup_started_at_epoch_s <= ?4))",
                params![repo, id, now, now.saturating_sub(86_400)],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Record how a cleanup begun with [`Store::begin_workspace_cleanup`]
    /// ended. Only a row still marked `running` by *that attempt* is touched:
    /// `attempt_started_at_epoch_s` is the `now_epoch_s` the attempt passed to
    /// `begin_workspace_cleanup`, so an attempt that outlived a stale-mark
    /// takeover cannot clear or fail the newer attempt's mark.
    ///
    /// - [`CleanupResult::Cleaned`] lifts the mark and stamps
    ///   `last_cleaned_at_epoch_s`, so the same untouched workspace is not
    ///   picked again.
    /// - [`CleanupResult::Skipped`] lifts the mark without stamping it: the
    ///   step declined (the workspace was in use), so nothing was cleaned.
    /// - [`CleanupResult::Failed`] leaves the mark in place as `failed`, which
    ///   keeps the workspace out of the pool until a retry succeeds.
    pub fn finish_workspace_cleanup(
        &self,
        repo: &str,
        workspace_id: &str,
        result: CleanupResult,
        attempt_started_at_epoch_s: i64,
        now_epoch_s: i64,
    ) -> Result<(), CubeError> {
        let (status, cleaned_at): (Option<&str>, Option<i64>) = match result {
            CleanupResult::Cleaned => (None, Some(now_epoch_s)),
            CleanupResult::Skipped => (None, None),
            CleanupResult::Failed => (Some(CleanupStatus::Failed.as_str()), None),
        };
        self.connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    cleanup_status = ?3,
                    last_cleaned_at_epoch_s = COALESCE(?4, last_cleaned_at_epoch_s)
                WHERE repo = ?1 AND workspace_id = ?2 AND cleanup_status = ?5
                  AND cleanup_started_at_epoch_s = ?6
                "#,
                params![
                    repo,
                    workspace_id,
                    status,
                    cleaned_at,
                    CleanupStatus::Running.as_str(),
                    attempt_started_at_epoch_s,
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    /// Lift every `failed` cleanup mark (optionally only on one workspace id),
    /// returning those workspaces to the pool. A `running` mark is left alone.
    /// Returns how many marks were lifted.
    pub fn clear_failed_cleanup_marks(&self, workspace_id: Option<&str>) -> Result<usize, CubeError> {
        self.connection
            .execute(
                r#"
                UPDATE workspaces
                SET cleanup_status = NULL,
                    last_cleaned_at_epoch_s = CAST(strftime('%s', 'now') AS INTEGER)
                WHERE cleanup_status = ?1 AND (?2 IS NULL OR workspace_id = ?2)
                "#,
                params![CleanupStatus::Failed.as_str(), workspace_id],
            )
            .map_err(CubeError::Storage)
    }

    /// The cleanup mark on one workspace, `None` when it carries none (or does
    /// not exist).
    pub fn get_workspace_cleanup_status(
        &self,
        repo: &str,
        workspace_id: &str,
    ) -> Result<Option<CleanupStatus>, CubeError> {
        let raw: Option<Option<String>> = self
            .connection
            .query_row(
                "SELECT cleanup_status FROM workspaces WHERE repo = ?1 AND workspace_id = ?2",
                params![repo, workspace_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(CubeError::Storage)?;
        Ok(raw.flatten().and_then(|status| status.parse().ok()))
    }

    /// Cleanup bookkeeping for every workspace of `repo` (or of every repo).
    pub fn list_workspace_cleanup_states(&self, repo: Option<&str>) -> Result<Vec<WorkspaceCleanupState>, CubeError> {
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    cleanup_status,
                    cleanup_started_at_epoch_s,
                    last_cleaned_at_epoch_s
                FROM workspaces
                WHERE (?1 IS NULL OR repo = ?1)
                ORDER BY repo, workspace_id
                "#,
            )
            .map_err(CubeError::Storage)?;
        let rows = statement
            .query_map(params![repo], |row| {
                let status: Option<String> = row.get(2)?;
                Ok(WorkspaceCleanupState {
                    repo: row.get(0)?,
                    workspace_id: row.get(1)?,
                    status: status.and_then(|raw| raw.parse().ok()),
                    started_at_epoch_s: row.get(3)?,
                    last_cleaned_at_epoch_s: row.get(4)?,
                })
            })
            .map_err(CubeError::Storage)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(CubeError::Storage)
    }

    pub fn get_pool_metadata_i(&self, key: &str) -> Result<Option<i64>, CubeError> {
        self.connection
            .query_row(
                "SELECT value_i FROM pool_metadata WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(CubeError::Storage)
    }

    pub fn set_pool_metadata_i(&self, key: &str, value: i64) -> Result<(), CubeError> {
        self.connection
            .execute(
                "INSERT INTO pool_metadata (key, value_i) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value_i = excluded.value_i",
                params![key, value],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    pub fn upsert_workspace_setup_state(&self, state: &WorkspaceSetupState) -> Result<(), CubeError> {
        self.connection
            .execute(
                r#"
                INSERT INTO workspace_setup (
                    repo,
                    workspace_id,
                    step_id,
                    fingerprint,
                    last_run_epoch_s
                ) VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(repo, workspace_id, step_id) DO UPDATE SET
                    fingerprint = excluded.fingerprint,
                    last_run_epoch_s = excluded.last_run_epoch_s
                "#,
                params![
                    state.repo,
                    state.workspace_id,
                    state.step_id,
                    state.fingerprint,
                    state.last_run_epoch_s,
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(())
    }

    pub fn list_workspace_setup_states(
        &self,
        repo: &str,
        workspace_id: &str,
    ) -> Result<Vec<WorkspaceSetupState>, CubeError> {
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT repo, workspace_id, step_id, fingerprint, last_run_epoch_s
                FROM workspace_setup
                WHERE repo = ?1 AND workspace_id = ?2
                ORDER BY step_id
                "#,
            )
            .map_err(CubeError::Storage)?;
        let rows = statement
            .query_map(params![repo, workspace_id], row_to_workspace_setup_state)
            .map_err(CubeError::Storage)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(CubeError::Storage)
    }

    /// Force-release a lease without checking holder ownership. Used for
    /// orphan reclamation on engine restart.
    pub fn force_release_lease(
        &self,
        lease_id: &str,
        reason: Option<&str>,
    ) -> Result<Option<WorkspaceRecord>, CubeError> {
        // Same SQL as release_workspace today; the distinction is at the
        // CLI/callsite level where force-release skips the workspace reset.
        // Holder/ownership checks aren't enforced anywhere in the store yet,
        // so this is a thin wrapper for now.
        self.release_workspace(lease_id, reason)
    }

    /// Update the expiry for a leased workspace. Returns the updated row,
    /// or None if no workspace currently holds the lease id.
    pub fn heartbeat_lease(
        &self,
        lease_id: &str,
        new_expires_at_epoch_s: Option<i64>,
    ) -> Result<Option<WorkspaceRecord>, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET lease_expires_at_epoch_s = ?2
                WHERE lease_id = ?1 AND state = ?3
                "#,
                params![lease_id, new_expires_at_epoch_s, WorkspaceState::Leased.as_str(),],
            )
            .map_err(CubeError::Storage)?;
        if updated == 0 {
            return Ok(None);
        }
        self.get_workspace_by_lease(lease_id)
    }

    /// Sweep leases whose expiry is at or before `now_epoch_s`; flip them
    /// back to `free` and record `expired` as the release reason. Returns
    /// one [`ExpiredLease`] entry per swept row so callers can audit them
    /// and apply per-workspace policy (e.g., refuse to destructively
    /// reset a workspace whose `@` still has the prior lease holder's
    /// work) — the original signature only returned a count, which made
    /// it impossible for the lease handler to tell apart "claimed a
    /// genuinely free workspace" from "claimed a workspace that was
    /// just reclaimed out from under a still-active worker."
    pub fn expire_stale_leases(&self, repo: &str, now_epoch_s: i64) -> Result<Vec<ExpiredLease>, CubeError> {
        let transaction = self.connection.unchecked_transaction().map_err(CubeError::Storage)?;
        let swept = {
            let mut statement = transaction
                .prepare(
                    r#"
                    SELECT workspace_id, lease_id, holder, task, leased_at_epoch_s, lease_expires_at_epoch_s
                    FROM workspaces
                    WHERE repo = ?1
                      AND state = ?2
                      AND lease_expires_at_epoch_s IS NOT NULL
                      AND lease_expires_at_epoch_s <= ?3
                    "#,
                )
                .map_err(CubeError::Storage)?;
            let rows = statement
                .query_map(params![repo, WorkspaceState::Leased.as_str(), now_epoch_s], |row| {
                    Ok(ExpiredLease {
                        workspace_id: row.get(0)?,
                        lease_id: row.get(1)?,
                        holder: row.get(2)?,
                        task: row.get(3)?,
                        leased_at_epoch_s: row.get(4)?,
                        lease_expires_at_epoch_s: row.get(5)?,
                    })
                })
                .map_err(CubeError::Storage)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(CubeError::Storage)?
        };
        if swept.is_empty() {
            transaction.rollback().map_err(CubeError::Storage)?;
            return Ok(swept);
        }
        transaction
            .execute(
                r#"
                UPDATE workspaces
                SET
                    state = ?2,
                    lease_id = NULL,
                    last_holder = COALESCE(holder, last_holder),
                    last_task = COALESCE(task, last_task),
                    holder = NULL,
                    task = NULL,
                    leased_at_epoch_s = NULL,
                    lease_expires_at_epoch_s = NULL,
                    head_commit = NULL,
                    last_release_reason = 'expired',
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    probe_failures = 0,
                    last_catchup_at_epoch_s = NULL,
                    last_catchup_op_head = NULL,
                    last_activity_at_epoch_s = ?4
                WHERE repo = ?1
                  AND state = ?3
                  AND lease_expires_at_epoch_s IS NOT NULL
                  AND lease_expires_at_epoch_s <= ?4
                "#,
                params![
                    repo,
                    WorkspaceState::Free.as_str(),
                    WorkspaceState::Leased.as_str(),
                    now_epoch_s,
                ],
            )
            .map_err(CubeError::Storage)?;
        transaction.commit().map_err(CubeError::Storage)?;
        Ok(swept)
    }

    pub fn insert_change(&self, record: &ChangeRecord) -> Result<ChangeRecord, CubeError> {
        self.connection
            .execute(
                r#"
                INSERT INTO changes (
                    change_id,
                    repo,
                    workspace_path,
                    parent_change_id,
                    title,
                    jj_change_id,
                    head_commit,
                    created_at_epoch_s
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
                params![
                    record.change_id,
                    record.repo,
                    path_to_string(&record.workspace_path),
                    record.parent_change_id,
                    record.title,
                    record.jj_change_id,
                    record.head_commit,
                    record.created_at_epoch_s,
                ],
            )
            .map_err(CubeError::Storage)?;

        self.get_change(&record.change_id)?
            .ok_or_else(|| CubeError::ChangeNotFound(record.change_id.clone()))
    }

    pub fn get_change(&self, change_id: &str) -> Result<Option<ChangeRecord>, CubeError> {
        self.connection
            .query_row(
                r#"
                SELECT
                    change_id,
                    repo,
                    workspace_path,
                    parent_change_id,
                    title,
                    jj_change_id,
                    head_commit,
                    created_at_epoch_s
                FROM changes
                WHERE change_id = ?1
                "#,
                params![change_id],
                row_to_change_record,
            )
            .optional()
            .map_err(CubeError::Storage)
    }

    fn migrate(&self) -> Result<(), CubeError> {
        self.connection
            .execute_batch(
                r#"
                PRAGMA foreign_keys = ON;

                CREATE TABLE IF NOT EXISTS repos (
                    repo TEXT PRIMARY KEY,
                    origin TEXT NOT NULL,
                    main_branch TEXT NOT NULL,
                    workspace_root TEXT NOT NULL,
                    workspace_prefix TEXT NOT NULL,
                    source_path TEXT,
                    clone_command TEXT
                );

                CREATE INDEX IF NOT EXISTS repos_origin_idx
                    ON repos(origin);

                CREATE TABLE IF NOT EXISTS workspaces (
                    repo TEXT NOT NULL,
                    workspace_id TEXT NOT NULL,
                    workspace_path TEXT NOT NULL UNIQUE,
                    state TEXT NOT NULL,
                    lease_id TEXT,
                    holder TEXT,
                    task TEXT,
                    leased_at_epoch_s INTEGER,
                    lease_expires_at_epoch_s INTEGER,
                    head_commit TEXT,
                    last_release_reason TEXT,
                    health_status TEXT,
                    unhealthy_since_epoch_s INTEGER,
                    last_holder TEXT,
                    last_task TEXT,
                    last_activity_at_epoch_s INTEGER,
                    cleanup_status TEXT,
                    cleanup_started_at_epoch_s INTEGER,
                    last_cleaned_at_epoch_s INTEGER,
                    probe_timed_out_at_epoch_s INTEGER,
                    probe_backoff_until_epoch_s INTEGER,
                    probe_timeout_count INTEGER NOT NULL DEFAULT 0,
                    last_catchup_at_epoch_s INTEGER,
                    last_catchup_op_head TEXT,
                    catchup_retry_after_epoch_s INTEGER,
                    catchup_fail_count INTEGER NOT NULL DEFAULT 0,
                    lease_generation INTEGER NOT NULL DEFAULT 0,
                    probe_failed_since_epoch_s INTEGER,
                    probe_failures INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY(repo, workspace_id),
                    FOREIGN KEY(repo) REFERENCES repos(repo) ON DELETE CASCADE
                );

                CREATE INDEX IF NOT EXISTS workspaces_repo_state_idx
                    ON workspaces(repo, state);

                CREATE TABLE IF NOT EXISTS changes (
                    change_id TEXT PRIMARY KEY,
                    repo TEXT NOT NULL,
                    workspace_path TEXT NOT NULL,
                    parent_change_id TEXT,
                    title TEXT NOT NULL,
                    jj_change_id TEXT NOT NULL,
                    head_commit TEXT NOT NULL,
                    created_at_epoch_s INTEGER NOT NULL,
                    FOREIGN KEY(repo) REFERENCES repos(repo) ON DELETE CASCADE,
                    FOREIGN KEY(parent_change_id) REFERENCES changes(change_id) ON DELETE SET NULL
                );

                CREATE INDEX IF NOT EXISTS changes_repo_created_idx
                    ON changes(repo, created_at_epoch_s);

                CREATE TABLE IF NOT EXISTS workspace_setup (
                    repo TEXT NOT NULL,
                    workspace_id TEXT NOT NULL,
                    step_id TEXT NOT NULL,
                    fingerprint TEXT NOT NULL,
                    last_run_epoch_s INTEGER NOT NULL,
                    PRIMARY KEY(repo, workspace_id, step_id),
                    FOREIGN KEY(repo, workspace_id)
                        REFERENCES workspaces(repo, workspace_id)
                        ON DELETE CASCADE
                );

                CREATE TABLE IF NOT EXISTS pool_metadata (
                    key TEXT PRIMARY KEY,
                    value_i INTEGER
                );
                "#,
            )
            .map_err(CubeError::Storage)?;

        // Additive column upgrades for existing databases. New CREATE TABLE
        // already includes these, but ALTER lets us pick them up on a DB
        // that pre-dates this code.
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN lease_expires_at_epoch_s INTEGER",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN last_release_reason TEXT",
        )?;
        try_add_column(&self.connection, "ALTER TABLE workspaces ADD COLUMN health_status TEXT")?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN unhealthy_since_epoch_s INTEGER",
        )?;
        try_add_column(&self.connection, "ALTER TABLE repos ADD COLUMN clone_command TEXT")?;
        // Snapshots of `holder` / `task` taken as the lease ends, so retention
        // salvage (which runs days later, when the live columns are long since
        // NULL) can still attribute the work it captures.
        try_add_column(&self.connection, "ALTER TABLE workspaces ADD COLUMN last_holder TEXT")?;
        try_add_column(&self.connection, "ALTER TABLE workspaces ADD COLUMN last_task TEXT")?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN last_activity_at_epoch_s INTEGER",
        )?;
        // Workspace cleanup bookkeeping (see `Store::begin_workspace_cleanup`).
        // `cleanup_status` doubles as the lease-exclusion mark: every claim
        // query filters on `cleanup_status IS NULL`.
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN cleanup_status TEXT",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN cleanup_started_at_epoch_s INTEGER",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN last_cleaned_at_epoch_s INTEGER",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN probe_timed_out_at_epoch_s INTEGER",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN probe_backoff_until_epoch_s INTEGER",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN probe_timeout_count INTEGER NOT NULL DEFAULT 0",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN last_catchup_at_epoch_s INTEGER",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN last_catchup_op_head TEXT",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN catchup_retry_after_epoch_s INTEGER",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN catchup_fail_count INTEGER NOT NULL DEFAULT 0",
        )?;
        // Claim stamp of this workspace; see `WorkspaceRecord::lease_generation`.
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN lease_generation INTEGER NOT NULL DEFAULT 0",
        )?;
        // Clock of the first consecutive `jj status` failure on a free
        // workspace, cleared on a successful probe, claim, or release. The
        // background stuck-prune pass uses it to age out workspaces whose
        // health probe never completes.
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN probe_failed_since_epoch_s INTEGER",
        )?;
        // Exponential backoff state for free workspaces whose lease health
        // probe timed out or errored.
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN probe_failures INTEGER NOT NULL DEFAULT 0",
        )?;
        try_add_column(
            &self.connection,
            "ALTER TABLE workspaces ADD COLUMN probe_backoff_until_epoch_s INTEGER",
        )?;
        // Per-repo high-water mark of issued stamps. It outlives workspace
        // rows, so a workspace id re-minted after its row was deleted can never
        // be stamped with a value an earlier incarnation already issued.
        self.connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS repo_lease_generations (
                    repo TEXT PRIMARY KEY,
                    high INTEGER NOT NULL
                );
                INSERT INTO repo_lease_generations (repo, high)
                SELECT repo, MAX(lease_generation) FROM workspaces GROUP BY repo
                ON CONFLICT(repo) DO UPDATE SET high = MAX(high, excluded.high);",
            )
            .map_err(CubeError::Storage)?;

        // Created after the ALTERs above so it also lands on a database whose
        // `workspaces` table pre-dates the `health_status` column.
        //
        // The lease hot path selects candidates by (repo, state,
        // health_status). Once the cached health verdict became authoritative
        // — rather than something re-derived from the filesystem on every
        // lease — this composite is what keeps candidate selection an indexed
        // lookup instead of a scan of every workspace row for the repo.
        self.connection
            .execute_batch(
                r#"
                CREATE INDEX IF NOT EXISTS workspaces_repo_state_health_idx
                    ON workspaces(repo, state, health_status);
                "#,
            )
            .map_err(CubeError::Storage)?;

        Ok(())
    }
}

/// Issue the next lease generation for a claim in `repo`. Stamps are drawn from
/// a per-repo counter seeded above every stamp already on a workspace row, so
/// they are unique across the repo's whole history, including rows that were
/// deleted and later re-minted under the same workspace id.
fn next_lease_generation(transaction: &rusqlite::Transaction<'_>, repo: &str) -> Result<i64, CubeError> {
    transaction
        .execute(
            r#"
            INSERT INTO repo_lease_generations (repo, high)
            VALUES (?1, (SELECT COALESCE(MAX(lease_generation), 0) + 1 FROM workspaces WHERE repo = ?1))
            ON CONFLICT(repo) DO UPDATE SET high = high + 1
            "#,
            params![repo],
        )
        .map_err(CubeError::Storage)?;
    transaction
        .query_row(
            "SELECT high FROM repo_lease_generations WHERE repo = ?1",
            params![repo],
            |row| row.get(0),
        )
        .map_err(CubeError::Storage)
}

fn try_add_column(connection: &Connection, sql: &str) -> Result<(), CubeError> {
    match connection.execute(sql, []) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(_, Some(msg))) if msg.contains("duplicate column name") => Ok(()),
        Err(e) => Err(CubeError::Storage(e)),
    }
}

/// Lease-exclusion mark on a workspace. Repo-declared cleanup owns
/// [`Self::Running`] / [`Self::Failed`]; background idle catch-up owns
/// [`Self::Catchup`]. A workspace with any of these is not leasable
/// (`cleanup_status IS NULL` on every claim query).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Running,
    Failed,
    /// Idle catch-up is refreshing this workspace's working copy. Disjoint
    /// from repo cleanup so a crashed catch-up cannot be mistaken for a dead
    /// cleanup (and cannot run the repo's cleanup command), and so catch-up
    /// cannot steal or clear a live/`failed` cleanup mark.
    Catchup,
}

impl CleanupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Failed => "failed",
            Self::Catchup => "catchup",
        }
    }

    /// Repo-cleanup marks that withhold a workspace and should accelerate
    /// pool-GC retry. Idle catch-up's [`Self::Catchup`] is not one of these.
    pub fn is_repo_cleanup(self) -> bool {
        matches!(self, Self::Running | Self::Failed)
    }
}

impl std::str::FromStr for CleanupStatus {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "running" => Ok(Self::Running),
            "failed" => Ok(Self::Failed),
            "catchup" => Ok(Self::Catchup),
            _ => Err(()),
        }
    }
}

/// How a cleanup ended, as reported to [`Store::finish_workspace_cleanup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupResult {
    Cleaned,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceCleanupState {
    pub repo: String,
    pub workspace_id: String,
    pub status: Option<CleanupStatus>,
    /// When the most recent cleanup attempt began.
    pub started_at_epoch_s: Option<i64>,
    pub last_cleaned_at_epoch_s: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSetupState {
    pub repo: String,
    pub workspace_id: String,
    pub step_id: String,
    pub fingerprint: String,
    pub last_run_epoch_s: i64,
}

fn row_to_workspace_setup_state(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceSetupState> {
    Ok(WorkspaceSetupState {
        repo: row.get(0)?,
        workspace_id: row.get(1)?,
        step_id: row.get(2)?,
        fingerprint: row.get(3)?,
        last_run_epoch_s: row.get(4)?,
    })
}

fn path_to_string(path: &Path) -> String {
    path.display().to_string()
}

fn row_to_repo_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RepoRecord> {
    Ok(RepoRecord {
        repo: row.get(0)?,
        origin: row.get(1)?,
        main_branch: row.get(2)?,
        workspace_root: row.get::<_, String>(3)?.into(),
        workspace_prefix: row.get(4)?,
        source: row.get::<_, Option<String>>(5)?.map(Into::into),
        clone_command: row.get(6)?,
    })
}

/// Wall-clock seconds since the Unix epoch, for the store's own timestamp
/// columns. A clock that is somehow before the epoch yields 0, which reads as
/// "maximally stale" — the safe direction for every consumer here, since the
/// only thing an old timestamp does is make a *free* workspace eligible for a
/// reclamation pass that independently verifies it holds nothing.
fn now_epoch_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn row_to_workspace_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRecord> {
    let state_raw: String = row.get(3)?;
    let health_raw: Option<String> = row.get(11)?;
    Ok(WorkspaceRecord {
        repo: row.get(0)?,
        workspace_id: row.get(1)?,
        workspace_path: row.get::<_, String>(2)?.into(),
        state: state_raw.parse::<WorkspaceState>().map_err(|()| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::<dyn std::error::Error + Send + Sync>::from(format!("invalid workspace state `{state_raw}`")),
            )
        })?,
        lease_id: row.get(4)?,
        holder: row.get(5)?,
        task: row.get(6)?,
        leased_at_epoch_s: row.get(7)?,
        lease_expires_at_epoch_s: row.get(8)?,
        head_commit: row.get(9)?,
        last_release_reason: row.get(10)?,
        health_status: health_raw.as_deref().and_then(|h| h.parse().ok()),
        unhealthy_since_epoch_s: row.get(12)?,
        last_holder: row.get(13)?,
        last_task: row.get(14)?,
        last_activity_at_epoch_s: row.get(15)?,
        lease_generation: row.get(16)?,
        probe_failures: row.get::<_, i64>(17)?.max(0) as u32,
        probe_backoff_until_epoch_s: row.get(18)?,
    })
}

fn row_to_change_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChangeRecord> {
    Ok(ChangeRecord {
        change_id: row.get(0)?,
        repo: row.get(1)?,
        workspace_path: row.get::<_, String>(2)?.into(),
        parent_change_id: row.get(3)?,
        title: row.get(4)?,
        jj_change_id: row.get(5)?,
        head_commit: row.get(6)?,
        created_at_epoch_s: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::metadata::{ChangeRecord, RepoRecord, WorkspaceCandidate, WorkspaceRecord, WorkspaceState};

    use super::{EffectiveState, Store, WorkspaceListFilter};

    fn open_store() -> (TempDir, Store) {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = Store::open_at(tempdir.path().join("state.db")).expect("store");
        (tempdir, store)
    }

    /// The idle clock the reclamation passes key off. It must survive the
    /// release that ends a lease — unlike `leased_at_epoch_s`, which describes
    /// the *current* lease and is nulled — or a free workspace would have no
    /// answer to "how long has this been sitting here?" and every one of them
    /// would look equally, maximally idle.
    #[test]
    fn last_activity_is_stamped_on_claim_and_survives_release() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@github.com:spinyfin/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .expect("repo");
        store
            .sync_workspaces(
                "mono",
                &[WorkspaceCandidate {
                    workspace_id: "mono-agent-001".to_string(),
                    workspace_path: workspace_root.join("mono-agent-001"),
                }],
            )
            .expect("sync");

        // A row adopted from disk has never been leased, so it has no clock.
        let discovered = store.list_workspaces("mono").expect("list").pop().expect("row");
        assert_eq!(discovered.last_activity_at_epoch_s, None);

        let claimed = store
            .claim_specific_workspace("mono", "mono-agent-001", "boss", "task", "lease-1", 1_700_000_000, None)
            .expect("claim")
            .expect("claimed");
        assert_eq!(claimed.last_activity_at_epoch_s, Some(1_700_000_000));

        let released = store
            .release_workspace("lease-1", Some("done"))
            .expect("release")
            .expect("released");
        assert_eq!(released.state, WorkspaceState::Free);
        assert_eq!(released.leased_at_epoch_s, None, "the current-lease clock is cleared");
        let activity = released
            .last_activity_at_epoch_s
            .expect("the idle clock must survive the release");
        assert!(
            activity >= 1_700_000_000,
            "release should advance the idle clock, got {activity}",
        );
        // And it is durable, not just present on the returned struct.
        let reread = store.list_workspaces("mono").expect("list").pop().expect("row");
        assert_eq!(reread.last_activity_at_epoch_s, Some(activity));

        // Every claim bumps the generation; release and re-listing keep it.
        assert_eq!(discovered.lease_generation, 0);
        assert_eq!(claimed.lease_generation, 1);
        assert_eq!(released.lease_generation, 1, "release must not reset the generation");
        assert_eq!(reread.lease_generation, 1);
        let reclaimed = store
            .claim_workspace("mono", "boss", "task", "lease-2", 1_700_000_100, None, None)
            .expect("claim")
            .expect("claimed");
        assert_eq!(reclaimed.lease_generation, 2);
    }

    /// A workspace id re-minted after its row was deleted must not reuse a
    /// claim stamp the earlier incarnation already issued, or a holder of the
    /// old lease could mistake the new incarnation for its own.
    #[test]
    fn lease_generation_is_not_reissued_after_a_workspace_row_is_recreated() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@github.com:spinyfin/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .expect("repo");
        let candidate = WorkspaceCandidate {
            workspace_id: "mono-agent-120".to_string(),
            workspace_path: workspace_root.join("mono-agent-120"),
        };
        store
            .sync_workspaces("mono", std::slice::from_ref(&candidate))
            .expect("sync");
        let first = store
            .claim_specific_workspace("mono", "mono-agent-120", "boss", "a", "lease-a", 1_700_000_000, None)
            .expect("claim")
            .expect("claimed");
        store.release_workspace("lease-a", None).expect("release");
        // Simulate an upgraded database before the high-water table existed.
        store
            .connection
            .execute_batch("DROP TABLE repo_lease_generations")
            .unwrap();
        store.migrate().unwrap();
        store.forget_workspace("mono", "mono-agent-120").expect("forget");
        store.sync_workspaces("mono", &[candidate]).expect("resync");
        let recreated = store
            .claim_specific_workspace("mono", "mono-agent-120", "boss", "b", "lease-b", 1_700_000_100, None)
            .expect("claim")
            .expect("claimed");
        assert_ne!(first.lease_generation, recreated.lease_generation);
        assert!(recreated.lease_generation > first.lease_generation);
    }

    /// TTL expiry frees a workspace without anyone calling `release`, so it has
    /// to stamp the idle clock too — otherwise a workspace reclaimed from a
    /// dead holder would read as never-used and sort first for removal.
    #[test]
    fn last_activity_is_stamped_when_a_stale_lease_expires() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@github.com:spinyfin/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .expect("repo");
        store
            .sync_workspaces(
                "mono",
                &[WorkspaceCandidate {
                    workspace_id: "mono-agent-001".to_string(),
                    workspace_path: workspace_root.join("mono-agent-001"),
                }],
            )
            .expect("sync");
        store
            .claim_specific_workspace(
                "mono",
                "mono-agent-001",
                "boss",
                "task",
                "lease-1",
                1_700_000_000,
                Some(1_700_000_100),
            )
            .expect("claim")
            .expect("claimed");

        let expired = store.expire_stale_leases("mono", 1_700_000_200).expect("expire");
        assert_eq!(expired.len(), 1);

        let reread = store.list_workspaces("mono").expect("list").pop().expect("row");
        assert_eq!(reread.state, WorkspaceState::Free);
        assert_eq!(
            reread.last_activity_at_epoch_s,
            Some(1_700_000_200),
            "expiry stamps the sweep time as the workspace's last activity",
        );
    }

    #[test]
    fn list_workspaces_defaults_to_empty() {
        let (_tempdir, store) = open_store();
        let config = RepoRecord {
            repo: "mono".to_string(),
            origin: "git@github.com:spinyfin/mono.git".to_string(),
            main_branch: "main".to_string(),
            workspace_root: "/tmp/workspaces".into(),
            workspace_prefix: "mono-agent-".to_string(),
            source: None,
            clone_command: None,
        };
        store.upsert_repo(&config).expect("repo");

        let workspaces = store.list_workspaces("mono").expect("workspaces");
        assert!(workspaces.is_empty());
    }

    #[test]
    fn sync_workspaces_prunes_deleted_free_rows() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        let config = RepoRecord {
            repo: "mono".to_string(),
            origin: "git@github.com:spinyfin/mono.git".to_string(),
            main_branch: "main".to_string(),
            workspace_root: workspace_root.clone(),
            workspace_prefix: "mono-agent-".to_string(),
            source: None,
            clone_command: None,
        };
        store.upsert_repo(&config).expect("repo");

        store
            .sync_workspaces(
                "mono",
                &[
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-001".to_string(),
                        workspace_path: workspace_root.join("mono-agent-001"),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-002".to_string(),
                        workspace_path: workspace_root.join("mono-agent-002"),
                    },
                ],
            )
            .expect("initial sync");

        store
            .sync_workspaces(
                "mono",
                &[WorkspaceCandidate {
                    workspace_id: "mono-agent-002".to_string(),
                    workspace_path: workspace_root.join("mono-agent-002"),
                }],
            )
            .expect("prune sync");

        let workspaces = store.list_workspaces("mono").expect("workspaces");
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].workspace_id, "mono-agent-002");
    }

    #[test]
    fn list_workspaces_filtered_applies_repo_state_and_holder() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        for repo in ["mono", "flunge"] {
            store
                .upsert_repo(&RepoRecord {
                    repo: repo.to_string(),
                    origin: format!("git@example.com:org/{repo}.git"),
                    main_branch: "main".to_string(),
                    workspace_root: workspace_root.clone(),
                    workspace_prefix: format!("{repo}-agent-"),
                    source: None,
                    clone_command: None,
                })
                .expect("repo");
            store
                .sync_workspaces(
                    repo,
                    &[
                        WorkspaceCandidate {
                            workspace_id: format!("{repo}-agent-001"),
                            workspace_path: workspace_root.join(format!("{repo}-agent-001")),
                        },
                        WorkspaceCandidate {
                            workspace_id: format!("{repo}-agent-002"),
                            workspace_path: workspace_root.join(format!("{repo}-agent-002")),
                        },
                    ],
                )
                .expect("sync");
        }

        // lease one workspace in each repo with distinct holders
        store
            .claim_workspace("mono", "boss/worker-7", "demo", "lease-mono", 100, Some(1900), None)
            .expect("claim mono");
        store
            .claim_workspace("flunge", "alice@host:42", "fix", "lease-flunge", 100, Some(1900), None)
            .expect("claim flunge");

        // unfiltered: 4 workspaces total, ordered by repo then id
        let all = store
            .list_workspaces_filtered(&WorkspaceListFilter::default())
            .expect("list");
        assert_eq!(all.len(), 4);
        assert_eq!(
            all.iter()
                .map(|r| format!("{}/{}", r.repo, r.workspace_id))
                .collect::<Vec<_>>(),
            vec![
                "flunge/flunge-agent-001",
                "flunge/flunge-agent-002",
                "mono/mono-agent-001",
                "mono/mono-agent-002",
            ]
        );

        // repo filter
        let mono = store
            .list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some("mono"),
                ..Default::default()
            })
            .expect("list mono");
        assert_eq!(mono.len(), 2);
        assert!(mono.iter().all(|r| r.repo == "mono"));

        // state filter
        let leased = store
            .list_workspaces_filtered(&WorkspaceListFilter {
                effective_state: Some(EffectiveState::Leased),
                ..Default::default()
            })
            .expect("list leased");
        assert_eq!(leased.len(), 2);
        assert!(leased.iter().all(|r| r.state == WorkspaceState::Leased));

        // holder GLOB filter
        let boss_owned = store
            .list_workspaces_filtered(&WorkspaceListFilter {
                holder_pattern: Some("boss/*"),
                ..Default::default()
            })
            .expect("list boss");
        assert_eq!(boss_owned.len(), 1);
        assert_eq!(boss_owned[0].holder.as_deref(), Some("boss/worker-7"));

        // combined filters
        let mono_free = store
            .list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some("mono"),
                effective_state: Some(EffectiveState::Free),
                ..Default::default()
            })
            .expect("list mono free");
        assert_eq!(mono_free.len(), 1);
        assert_eq!(mono_free[0].workspace_id, "mono-agent-002");
    }

    #[test]
    fn ttl_lifecycle_expires_and_heartbeat_extends() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@example.com:org/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .expect("repo");
        store
            .sync_workspaces(
                "mono",
                &[
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-001".to_string(),
                        workspace_path: workspace_root.join("mono-agent-001"),
                    },
                    WorkspaceCandidate {
                        workspace_id: "mono-agent-002".to_string(),
                        workspace_path: workspace_root.join("mono-agent-002"),
                    },
                ],
            )
            .expect("sync");

        // Lease two workspaces with TTL of 100s, leased at t=0
        let lease_a = store
            .claim_workspace("mono", "alice", "fix", "lease-a", 0, Some(100), None)
            .expect("claim a")
            .expect("got record");
        let lease_b = store
            .claim_workspace("mono", "bob", "review", "lease-b", 0, Some(100), None)
            .expect("claim b")
            .expect("got record");
        assert_eq!(lease_a.lease_expires_at_epoch_s, Some(100));
        assert_eq!(lease_b.lease_expires_at_epoch_s, Some(100));

        // Heartbeat lease-a to extend it to t=500
        let beat = store
            .heartbeat_lease("lease-a", Some(500))
            .expect("heartbeat")
            .expect("found");
        assert_eq!(beat.lease_expires_at_epoch_s, Some(500));

        // Sweep at t=200 — only lease-b is past its TTL
        let reclaimed = store.expire_stale_leases("mono", 200).expect("sweep");
        assert_eq!(reclaimed.len(), 1);
        let swept = &reclaimed[0];
        assert_eq!(swept.workspace_id, "mono-agent-002");
        assert_eq!(swept.lease_id, "lease-b");
        assert_eq!(swept.holder.as_deref(), Some("bob"));
        assert_eq!(swept.task.as_deref(), Some("review"));
        assert_eq!(swept.lease_expires_at_epoch_s, Some(100));

        let after = store
            .list_workspaces_filtered(&WorkspaceListFilter {
                repo: Some("mono"),
                ..Default::default()
            })
            .expect("list");
        let by_id: std::collections::HashMap<&str, &WorkspaceRecord> =
            after.iter().map(|r| (r.workspace_id.as_str(), r)).collect();

        let a = by_id["mono-agent-001"];
        assert_eq!(a.state, WorkspaceState::Leased);
        assert_eq!(a.lease_id.as_deref(), Some("lease-a"));

        let b = by_id["mono-agent-002"];
        assert_eq!(b.state, WorkspaceState::Free);
        assert!(b.lease_id.is_none());
        assert_eq!(b.last_release_reason.as_deref(), Some("expired"));
    }

    #[test]
    fn release_records_reason() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@example.com:org/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .expect("repo");
        store
            .sync_workspaces(
                "mono",
                &[WorkspaceCandidate {
                    workspace_id: "mono-agent-001".to_string(),
                    workspace_path: workspace_root.join("mono-agent-001"),
                }],
            )
            .expect("sync");
        store
            .claim_workspace("mono", "alice", "fix", "lease-a", 0, Some(100), None)
            .expect("claim");

        let released = store
            .release_workspace("lease-a", Some("crash"))
            .expect("release")
            .expect("found");
        assert_eq!(released.last_release_reason.as_deref(), Some("crash"));
        assert_eq!(released.state, WorkspaceState::Free);
        assert!(released.lease_expires_at_epoch_s.is_none());
    }

    #[test]
    fn insert_and_get_change_round_trip() {
        let (tempdir, store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        let config = RepoRecord {
            repo: "mono".to_string(),
            origin: "git@github.com:spinyfin/mono.git".to_string(),
            main_branch: "main".to_string(),
            workspace_root,
            workspace_prefix: "mono-agent-".to_string(),
            source: None,
            clone_command: None,
        };
        store.upsert_repo(&config).expect("repo");

        let change = ChangeRecord {
            change_id: "chg_test".to_string(),
            repo: "mono".to_string(),
            workspace_path: tempdir.path().join("workspaces/mono-agent-001"),
            parent_change_id: None,
            title: "Add parser".to_string(),
            jj_change_id: "abc123xyz".to_string(),
            head_commit: "d34db33".to_string(),
            created_at_epoch_s: 123,
        };

        let inserted = store.insert_change(&change).expect("change");
        assert_eq!(inserted, change);
        let fetched = store.get_change("chg_test").expect("get");
        assert_eq!(fetched, Some(change));
    }

    #[test]
    fn delete_repo_cascades_workspaces_and_changes() {
        let (tempdir, mut store) = open_store();
        let workspace_root = tempdir.path().join("workspaces");
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@example.com:org/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .expect("repo");
        store
            .sync_workspaces(
                "mono",
                &[WorkspaceCandidate {
                    workspace_id: "mono-agent-001".to_string(),
                    workspace_path: workspace_root.join("mono-agent-001"),
                }],
            )
            .expect("sync");

        store
            .insert_change(&ChangeRecord {
                change_id: "chg_cascade_test".to_string(),
                repo: "mono".to_string(),
                workspace_path: workspace_root.join("mono-agent-001"),
                parent_change_id: None,
                title: "test".to_string(),
                jj_change_id: "abc123".to_string(),
                head_commit: "dead".to_string(),
                created_at_epoch_s: 1,
            })
            .expect("change");

        let removed = store.delete_repo("mono").expect("delete");
        assert!(removed, "delete_repo should return true when the repo existed");

        assert!(
            store.get_repo("mono").expect("get").is_none(),
            "repo row should be gone"
        );
        assert!(
            store.list_workspaces("mono").expect("list").is_empty(),
            "workspace rows should be cascade-deleted"
        );
        assert!(
            store.get_change("chg_cascade_test").expect("get").is_none(),
            "change row should be cascade-deleted"
        );
    }

    #[test]
    fn delete_repo_nonexistent_returns_false() {
        let (_tempdir, store) = open_store();
        let removed = store.delete_repo("does-not-exist").expect("delete");
        assert!(!removed, "delete_repo should return false for unknown repo");
    }

    fn seed_two_workspaces(tempdir: &TempDir, store: &mut Store) {
        let workspace_root = tempdir.path().join("workspaces");
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@github.com:spinyfin/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .expect("repo");
        let candidates: Vec<WorkspaceCandidate> = ["mono-agent-001", "mono-agent-002"]
            .iter()
            .map(|id| WorkspaceCandidate {
                workspace_id: id.to_string(),
                workspace_path: workspace_root.join(id),
            })
            .collect();
        store.sync_workspaces("mono", &candidates).expect("sync");
    }

    /// The mark is what keeps a lease off a workspace mid-cleanup, on every
    /// path that can claim one: the unconstrained claim skips it for the next
    /// free workspace, and the named claims refuse it outright.
    #[test]
    fn a_workspace_being_cleaned_cannot_be_claimed() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 100, 0)
                .expect("begin")
        );

        let claimed = store
            .claim_workspace("mono", "boss", "task", "lease-1", 200, None, None)
            .expect("claim")
            .expect("another workspace is free");
        assert_eq!(claimed.workspace_id, "mono-agent-002");

        // Nothing else is free: the only candidate left is the one being cleaned.
        assert!(
            store
                .claim_workspace("mono", "boss", "task", "lease-2", 200, None, None)
                .expect("claim")
                .is_none()
        );
        assert!(
            store
                .claim_workspace("mono", "boss", "task", "lease-3", 200, None, Some("mono-agent-001"))
                .expect("claim")
                .is_none(),
            "--prefer must not reach through the mark either"
        );
        assert!(
            store
                .claim_specific_workspace("mono", "mono-agent-001", "boss", "task", "lease-4", 200, None)
                .expect("claim")
                .is_none()
        );

        // Finishing lifts the mark and the workspace is claimable again.
        store
            .finish_workspace_cleanup("mono", "mono-agent-001", super::CleanupResult::Cleaned, 100, 300)
            .expect("finish");
        assert!(
            store
                .claim_specific_workspace("mono", "mono-agent-001", "boss", "task", "lease-5", 400, None)
                .expect("claim")
                .is_some()
        );
    }

    #[test]
    fn cleanup_cannot_begin_on_a_leased_or_unhealthy_workspace() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        store
            .claim_specific_workspace("mono", "mono-agent-001", "boss", "task", "lease-1", 100, None)
            .expect("claim")
            .expect("claimed");
        assert!(
            !store
                .begin_workspace_cleanup("mono", "mono-agent-001", 200, 0)
                .expect("begin"),
            "a leased workspace is never cleaned"
        );

        store
            .update_workspace_health("mono", "mono-agent-002", crate::metadata::WorkspaceHealth::Dirty)
            .expect("health");
        assert!(
            !store
                .begin_workspace_cleanup("mono", "mono-agent-002", 200, 0)
                .expect("begin"),
            "a dirty workspace holds recoverable work and must stay claimable"
        );
        let states = store.list_workspace_cleanup_states(Some("mono")).expect("states");
        assert!(states.iter().all(|state| state.status.is_none()));
    }

    #[test]
    fn a_failed_cleanup_keeps_its_mark_and_can_be_retried() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 100, 0)
                .expect("begin")
        );
        assert!(
            !store
                .begin_workspace_cleanup("mono", "mono-agent-001", 101, 0)
                .expect("begin"),
            "a fresh running cleanup is not taken over"
        );
        store
            .finish_workspace_cleanup("mono", "mono-agent-001", super::CleanupResult::Failed, 100, 110)
            .expect("finish");

        let state = store
            .list_workspace_cleanup_states(Some("mono"))
            .expect("states")
            .into_iter()
            .find(|state| state.workspace_id == "mono-agent-001")
            .expect("row");
        assert_eq!(state.status, Some(super::CleanupStatus::Failed));
        assert_eq!(state.last_cleaned_at_epoch_s, None, "a failure is not a cleaning");
        assert!(
            store
                .claim_specific_workspace("mono", "mono-agent-001", "boss", "task", "lease-1", 120, None)
                .expect("claim")
                .is_none(),
            "a failed cleanup is not leased in a broken state"
        );

        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 200, 0)
                .expect("retry"),
            "a failed mark is retryable"
        );
    }

    #[test]
    fn a_crashed_running_cleanup_is_taken_over_once_stale() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 100, 0)
                .expect("begin")
        );
        // Not yet stale: it began at 100 and staleness is "started at or before 50".
        assert!(
            !store
                .begin_workspace_cleanup("mono", "mono-agent-001", 200, 50)
                .expect("begin")
        );
        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 200, 150)
                .expect("begin")
        );
    }

    #[test]
    fn a_stale_attempt_cannot_finish_a_newer_attempts_mark() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 100, 0)
                .expect("begin")
        );
        // The first attempt is presumed dead and taken over...
        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 200, 150)
                .expect("begin")
        );
        // ...then wakes up and reports. It must not touch the newer mark.
        store
            .finish_workspace_cleanup("mono", "mono-agent-001", super::CleanupResult::Cleaned, 100, 210)
            .expect("finish");
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            Some(super::CleanupStatus::Running),
        );
        store
            .finish_workspace_cleanup("mono", "mono-agent-001", super::CleanupResult::Cleaned, 200, 220)
            .expect("finish");
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            None,
        );
    }

    #[test]
    fn a_skipped_cleanup_lifts_the_mark_without_recording_a_cleaning() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 100, 0)
                .expect("begin")
        );
        store
            .finish_workspace_cleanup("mono", "mono-agent-001", super::CleanupResult::Skipped, 100, 110)
            .expect("finish");

        let state = store
            .list_workspace_cleanup_states(Some("mono"))
            .expect("states")
            .into_iter()
            .find(|state| state.workspace_id == "mono-agent-001")
            .expect("row");
        assert_eq!(state.status, None);
        assert_eq!(state.last_cleaned_at_epoch_s, None);
    }

    #[test]
    fn catchup_reservation_never_steals_or_clears_repo_cleanup_marks() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        assert!(
            store
                .begin_workspace_cleanup("mono", "mono-agent-001", 100, 0)
                .expect("begin cleanup")
        );
        assert!(
            !store
                .begin_catchup_reservation("mono", "mono-agent-001", 200, 0)
                .expect("catchup"),
            "live repo cleanup must not be taken over"
        );
        assert!(
            !store
                .begin_catchup_reservation("mono", "mono-agent-001", 200, 150)
                .expect("stale catchup"),
            "stale repo-cleanup running mark must not be taken over by catch-up"
        );
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            Some(super::CleanupStatus::Running)
        );

        store
            .finish_workspace_cleanup("mono", "mono-agent-001", super::CleanupResult::Failed, 100, 110)
            .expect("fail");
        assert!(
            !store
                .begin_catchup_reservation("mono", "mono-agent-001", 200, 0)
                .expect("catchup vs failed"),
            "failed repo cleanup must not be taken over"
        );
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            Some(super::CleanupStatus::Failed)
        );
        assert!(
            !store
                .finish_catchup_reservation("mono", "mono-agent-001", 100)
                .expect("finish catchup"),
            "catch-up finish must not clear a repo-cleanup mark"
        );
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            Some(super::CleanupStatus::Failed)
        );
    }

    #[test]
    fn repo_cleanup_never_steals_a_catchup_reservation() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        assert!(
            store
                .begin_catchup_reservation("mono", "mono-agent-001", 100, 0)
                .expect("begin catchup")
        );
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            Some(super::CleanupStatus::Catchup)
        );
        assert!(
            !store
                .begin_workspace_cleanup("mono", "mono-agent-001", 200, 0)
                .expect("fresh cleanup")
        );
        assert!(
            !store
                .begin_workspace_cleanup("mono", "mono-agent-001", 200, 150)
                .expect("stale cleanup"),
            "stale catch-up mark must not be taken over as repo cleanup"
        );
        store
            .finish_workspace_cleanup("mono", "mono-agent-001", super::CleanupResult::Skipped, 100, 110)
            .expect("skipped cleanup finish");
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            Some(super::CleanupStatus::Catchup),
            "cleanup Skipped must not clear a catch-up reservation"
        );
        assert!(
            store
                .begin_catchup_reservation("mono", "mono-agent-001", 200, 150)
                .expect("stale catchup takeover")
        );
        assert!(
            store
                .finish_catchup_reservation("mono", "mono-agent-001", 200)
                .expect("finish")
        );
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            None
        );
    }

    #[test]
    fn catchup_fail_backoff_excludes_the_row_until_retry_after() {
        let (tempdir, mut store) = open_store();
        seed_two_workspaces(&tempdir, &mut store);

        store
            .record_workspace_probe_timeout("mono", "mono-agent-001", 50, 60, 3_600)
            .expect("urgent");
        let retry = store
            .record_workspace_catchup_failed("mono", "mono-agent-001", 100, 60, 1_800)
            .expect("fail")
            .expect("recorded");
        assert_eq!(retry.fail_count, 1);
        assert_eq!(retry.retry_after_epoch_s, 160);

        let listed = store
            .list_idle_catchup_candidates(Some("mono"), 150, 0)
            .expect("list before retry");
        assert!(
            listed.iter().all(|c| c.workspace_id != "mono-agent-001"),
            "failed workspace must be excluded until retry_after"
        );
        assert!(
            store
                .latest_urgent_catchup_timeout_epoch_s(150, 0)
                .expect("urgent")
                .is_none(),
            "urgent trigger must ignore a workspace still in fail backoff"
        );

        let listed = store
            .list_idle_catchup_candidates(Some("mono"), 160, 0)
            .expect("list at retry");
        assert!(
            listed.iter().any(|c| c.workspace_id == "mono-agent-001"),
            "workspace returns as a candidate once retry_after elapses"
        );
        assert_eq!(
            store.latest_urgent_catchup_timeout_epoch_s(160, 0).expect("urgent"),
            Some(50)
        );
    }
}
