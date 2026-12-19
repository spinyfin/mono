use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::{OptionalExtension, params};

use crate::app::CubeError;
use crate::metadata::{WorkspaceHealth, WorkspaceState};

use super::{CleanupStatus, Store};

/// Recorded probe-timeout backoff on a free workspace whose pre-lease
/// `jj status` timed out. Cleared as soon as background catch-up brings the
/// working copy current (or on claim/release).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceProbeBackoff {
    pub timed_out_at_epoch_s: i64,
    pub backoff_until_epoch_s: i64,
    pub timeout_count: i64,
}

/// Recorded fail-backoff after a background catch-up attempt errored.
/// Cleared on the next successful catch-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceCatchupRetry {
    pub retry_after_epoch_s: i64,
    pub fail_count: i64,
}

/// Snapshot of a free workspace eligible for background op-log catch-up.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct IdleCatchupCandidate {
    pub repo: String,
    pub workspace_id: String,
    pub workspace_path: PathBuf,
    pub last_activity_at_epoch_s: Option<i64>,
    pub last_catchup_at_epoch_s: Option<i64>,
    pub last_catchup_op_head: Option<String>,
    pub probe_backoff: Option<WorkspaceProbeBackoff>,
}

impl IdleCatchupCandidate {
    /// True when this workspace timed out a pre-lease probe and is waiting on
    /// background catch-up to lift its backoff.
    pub fn is_urgent(&self) -> bool {
        self.probe_backoff.is_some()
    }

    /// Most recent timestamp at which this workspace was either active on a
    /// lease or caught up by background maintenance (`None` if neither has ever
    /// happened).
    pub fn last_fresh_epoch_s(&self) -> Option<i64> {
        match (self.last_activity_at_epoch_s, self.last_catchup_at_epoch_s) {
            (Some(activity), Some(catchup)) => Some(activity.max(catchup)),
            (Some(activity), None) => Some(activity),
            (None, Some(catchup)) => Some(catchup),
            (None, None) => None,
        }
    }

    /// True when the workspace has neither been active nor caught up after
    /// `cutoff_epoch_s`.
    pub fn is_idle_past(&self, cutoff_epoch_s: i64) -> bool {
        self.last_fresh_epoch_s().is_none_or(|ts| ts <= cutoff_epoch_s)
    }
}

impl Store {
    /// Record that a pre-lease health probe timed out on a free workspace and
    /// apply exponential backoff (`initial_backoff_secs * 2^(streak-1)`, capped
    /// at `max_backoff_secs`) so subsequent leases skip it until background
    /// catch-up refreshes its working copy.
    ///
    /// Only applies to effective-free rows (`state = 'free'` and health `NULL`
    /// or `'clean'`), which is the exact set background catch-up services.
    pub fn record_workspace_probe_timeout(
        &mut self,
        repo: &str,
        workspace_id: &str,
        now_epoch_s: i64,
        initial_backoff_secs: i64,
        max_backoff_secs: i64,
    ) -> Result<Option<WorkspaceProbeBackoff>, CubeError> {
        let transaction = self.connection.transaction().map_err(CubeError::Storage)?;
        let current: Option<(i64, Option<i64>)> = transaction
            .query_row(
                r#"
                SELECT probe_timeout_count, probe_backoff_until_epoch_s
                FROM workspaces
                WHERE repo = ?1
                  AND workspace_id = ?2
                  AND state = ?3
                  AND (health_status IS NULL OR health_status = 'clean')
                "#,
                params![repo, workspace_id, WorkspaceState::Free.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(CubeError::Storage)?;

        let Some((current_count, current_until)) = current else {
            transaction.rollback().map_err(CubeError::Storage)?;
            return Ok(None);
        };

        let next_count = current_count.max(0).saturating_add(1);
        let shift = (next_count - 1).clamp(0, 16) as u32;
        let base = initial_backoff_secs.max(1);
        let cap = max_backoff_secs.max(base);
        let backoff_secs = base.saturating_mul(1_i64 << shift).min(cap);
        let backoff_until_epoch_s = now_epoch_s.saturating_add(backoff_secs).max(current_until.unwrap_or(0));

        transaction
            .execute(
                r#"
                UPDATE workspaces
                SET
                    probe_timed_out_at_epoch_s = ?3,
                    probe_backoff_until_epoch_s = MAX(COALESCE(probe_backoff_until_epoch_s, 0), ?4),
                    probe_timeout_count = ?5
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?6
                "#,
                params![
                    repo,
                    workspace_id,
                    now_epoch_s,
                    backoff_until_epoch_s,
                    next_count,
                    WorkspaceState::Free.as_str(),
                ],
            )
            .map_err(CubeError::Storage)?;
        transaction.commit().map_err(CubeError::Storage)?;

        Ok(Some(WorkspaceProbeBackoff {
            timed_out_at_epoch_s: now_epoch_s,
            backoff_until_epoch_s,
            timeout_count: next_count,
        }))
    }

    /// Clear any recorded probe-timeout backoff on `(repo, workspace_id)`.
    pub fn clear_workspace_probe_backoff(&self, repo: &str, workspace_id: &str) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    probe_failures = 0
                WHERE repo = ?1
                  AND workspace_id = ?2
                  AND (
                      probe_timed_out_at_epoch_s IS NOT NULL
                      OR probe_backoff_until_epoch_s IS NOT NULL
                      OR probe_timeout_count != 0
                      OR probe_failures != 0
                  )
                "#,
                params![repo, workspace_id],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Current probe-timeout backoff record for `(repo, workspace_id)`, if any.
    pub fn get_workspace_probe_backoff(
        &self,
        repo: &str,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceProbeBackoff>, CubeError> {
        let row: Option<(Option<i64>, Option<i64>, i64)> = self
            .connection
            .query_row(
                r#"
                SELECT probe_timed_out_at_epoch_s, probe_backoff_until_epoch_s, probe_timeout_count
                FROM workspaces
                WHERE repo = ?1 AND workspace_id = ?2
                "#,
                params![repo, workspace_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(CubeError::Storage)?;
        Ok(row.and_then(|(timed_out, until, count)| match (timed_out, until) {
            (Some(timed_out_at_epoch_s), Some(backoff_until_epoch_s)) => Some(WorkspaceProbeBackoff {
                timed_out_at_epoch_s,
                backoff_until_epoch_s,
                timeout_count: count,
            }),
            _ => None,
        }))
    }

    /// Unexpired probe-timeout backoffs for free workspaces in `repo` as of
    /// `now_epoch_s`, keyed by `workspace_id`.
    pub fn active_probe_backoffs(
        &self,
        repo: &str,
        now_epoch_s: i64,
    ) -> Result<HashMap<String, WorkspaceProbeBackoff>, CubeError> {
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT
                    workspace_id,
                    probe_timed_out_at_epoch_s,
                    probe_backoff_until_epoch_s,
                    probe_timeout_count
                FROM workspaces
                WHERE repo = ?1
                  AND state = ?2
                  AND probe_timed_out_at_epoch_s IS NOT NULL
                  AND probe_backoff_until_epoch_s IS NOT NULL
                  AND probe_backoff_until_epoch_s > ?3
                "#,
            )
            .map_err(CubeError::Storage)?;
        let rows = statement
            .query_map(params![repo, WorkspaceState::Free.as_str(), now_epoch_s], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    WorkspaceProbeBackoff {
                        timed_out_at_epoch_s: row.get(1)?,
                        backoff_until_epoch_s: row.get(2)?,
                        timeout_count: row.get(3)?,
                    },
                ))
            })
            .map_err(CubeError::Storage)?;
        rows.collect::<Result<HashMap<_, _>, _>>().map_err(CubeError::Storage)
    }

    /// Newest `probe_timed_out_at_epoch_s` across effective-free workspaces
    /// that catch-up may take now. `Some(ts)` means at least one timed-out
    /// workspace is waiting on catch-up (retry backoff elapsed, and not
    /// reserved for repo cleanup).
    pub fn latest_urgent_catchup_timeout_epoch_s(
        &self,
        now_epoch_s: i64,
        stale_before_epoch_s: i64,
    ) -> Result<Option<i64>, CubeError> {
        let latest: Option<Option<i64>> = self
            .connection
            .query_row(
                r#"
                SELECT MAX(probe_timed_out_at_epoch_s)
                FROM workspaces
                WHERE state = ?1
                  AND (health_status IS NULL OR health_status = 'clean')
                  AND probe_timed_out_at_epoch_s IS NOT NULL
                  AND (
                      (
                          cleanup_status IS NULL
                          AND (catchup_retry_after_epoch_s IS NULL OR catchup_retry_after_epoch_s <= ?2)
                      )
                      OR (
                          cleanup_status = ?3
                          AND cleanup_started_at_epoch_s <= ?4
                      )
                  )
                "#,
                params![
                    WorkspaceState::Free.as_str(),
                    now_epoch_s,
                    CleanupStatus::Catchup.as_str(),
                    stale_before_epoch_s,
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(CubeError::Storage)?;
        Ok(latest.flatten())
    }

    /// Cheap DB-only check for whether at least one effective-free workspace
    /// has been neither active nor caught up within `min_idle_secs` of
    /// `now_epoch_s`, or a stale catch-up reservation is waiting to be taken
    /// over.
    pub fn has_routine_catchup_candidates(
        &self,
        now_epoch_s: i64,
        min_idle_secs: i64,
        stale_before_epoch_s: i64,
    ) -> Result<bool, CubeError> {
        let cutoff = now_epoch_s.saturating_sub(min_idle_secs);
        let exists: Option<i64> = self
            .connection
            .query_row(
                r#"
                SELECT 1
                FROM workspaces
                WHERE state = ?1
                  AND (health_status IS NULL OR health_status = 'clean')
                  AND (
                      (
                          cleanup_status IS NULL
                          AND (catchup_retry_after_epoch_s IS NULL OR catchup_retry_after_epoch_s <= ?2)
                          AND (last_activity_at_epoch_s IS NULL OR last_activity_at_epoch_s <= ?3)
                          AND (last_catchup_at_epoch_s IS NULL OR last_catchup_at_epoch_s <= ?3)
                      )
                      OR (
                          cleanup_status = ?4
                          AND cleanup_started_at_epoch_s <= ?5
                      )
                  )
                LIMIT 1
                "#,
                params![
                    WorkspaceState::Free.as_str(),
                    now_epoch_s,
                    cutoff,
                    CleanupStatus::Catchup.as_str(),
                    stale_before_epoch_s,
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(CubeError::Storage)?;
        Ok(exists.is_some())
    }

    /// List effective-free workspaces catch-up may inspect now: unmarked rows
    /// whose fail-backoff has elapsed, plus stale catch-up reservations left
    /// by a killed worker. Repo-cleanup `running`/`failed` marks are never
    /// returned. Dirty and quarantined rows are excluded — they hold
    /// recoverable work and are not rewritten in place.
    pub fn list_idle_catchup_candidates(
        &self,
        repo: Option<&str>,
        now_epoch_s: i64,
        stale_before_epoch_s: i64,
    ) -> Result<Vec<IdleCatchupCandidate>, CubeError> {
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT
                    repo,
                    workspace_id,
                    workspace_path,
                    last_activity_at_epoch_s,
                    last_catchup_at_epoch_s,
                    last_catchup_op_head,
                    probe_timed_out_at_epoch_s,
                    probe_backoff_until_epoch_s,
                    probe_timeout_count
                FROM workspaces
                WHERE (?1 IS NULL OR repo = ?1)
                  AND state = ?2
                  AND (health_status IS NULL OR health_status = 'clean')
                  AND (
                      (
                          cleanup_status IS NULL
                          AND (catchup_retry_after_epoch_s IS NULL OR catchup_retry_after_epoch_s <= ?3)
                      )
                      OR (
                          cleanup_status = ?4
                          AND cleanup_started_at_epoch_s <= ?5
                      )
                  )
                ORDER BY repo, workspace_id
                "#,
            )
            .map_err(CubeError::Storage)?;
        let rows = statement
            .query_map(
                params![
                    repo,
                    WorkspaceState::Free.as_str(),
                    now_epoch_s,
                    CleanupStatus::Catchup.as_str(),
                    stale_before_epoch_s,
                ],
                |row| {
                    let timed_out: Option<i64> = row.get(6)?;
                    let backoff_until: Option<i64> = row.get(7)?;
                    let timeout_count: i64 = row.get(8)?;
                    let probe_backoff = match (timed_out, backoff_until) {
                        (Some(timed_out_at_epoch_s), Some(backoff_until_epoch_s)) => Some(WorkspaceProbeBackoff {
                            timed_out_at_epoch_s,
                            backoff_until_epoch_s,
                            timeout_count,
                        }),
                        _ => None,
                    };
                    Ok(IdleCatchupCandidate::builder()
                        .repo(row.get::<_, String>(0)?)
                        .workspace_id(row.get::<_, String>(1)?)
                        .workspace_path(PathBuf::from(row.get::<_, String>(2)?))
                        .maybe_last_activity_at_epoch_s(row.get(3)?)
                        .maybe_last_catchup_at_epoch_s(row.get(4)?)
                        .maybe_last_catchup_op_head(row.get::<_, Option<String>>(5)?)
                        .maybe_probe_backoff(probe_backoff)
                        .build())
                },
            )
            .map_err(CubeError::Storage)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(CubeError::Storage)
    }

    /// Reserve an effective-free workspace under the lease-exclusion
    /// `catchup` mark while background catch-up refreshes its working copy.
    ///
    /// Only `NULL` ↔ `catchup`: never takes over a repo-cleanup `running` or
    /// `failed` mark, so releasing the reservation cannot clear a half-cleaned
    /// workspace. A `catchup` mark older than `stale_before_epoch_s` is taken
    /// over so a killed worker's leftover does not withhold the row forever.
    pub fn begin_catchup_reservation(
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
                WHERE repo = ?1
                  AND workspace_id = ?2
                  AND state = ?5
                  AND (health_status IS NULL OR health_status = 'clean')
                  AND (
                      cleanup_status IS NULL
                      OR (cleanup_status = ?3 AND cleanup_started_at_epoch_s <= ?6)
                  )
                "#,
                params![
                    repo,
                    workspace_id,
                    CleanupStatus::Catchup.as_str(),
                    now_epoch_s,
                    WorkspaceState::Free.as_str(),
                    stale_before_epoch_s,
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Lift a catch-up reservation begun with [`Self::begin_catchup_reservation`].
    /// Only a row still marked `catchup` by *that attempt* is touched, so a
    /// stale takeover cannot be cleared by the dead worker's drop.
    pub fn finish_catchup_reservation(
        &self,
        repo: &str,
        workspace_id: &str,
        attempt_started_at_epoch_s: i64,
    ) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET cleanup_status = NULL
                WHERE repo = ?1
                  AND workspace_id = ?2
                  AND cleanup_status = ?3
                  AND cleanup_started_at_epoch_s = ?4
                "#,
                params![
                    repo,
                    workspace_id,
                    CleanupStatus::Catchup.as_str(),
                    attempt_started_at_epoch_s,
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Persist the outcome of a successful background working-copy catch-up:
    /// update cached health, clear any probe-timeout backoff record, and stamp
    /// `last_catchup_at_epoch_s` plus the store's observed single operation
    /// head so subsequent passes skip unchanged stores.
    pub fn record_workspace_catchup_succeeded(
        &self,
        repo: &str,
        workspace_id: &str,
        health: WorkspaceHealth,
        now_epoch_s: i64,
        op_head: Option<&str>,
    ) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    health_status = ?3,
                    unhealthy_since_epoch_s = CASE
                        WHEN ?3 IN ('dirty', 'conflicted', 'quarantined')
                            THEN COALESCE(unhealthy_since_epoch_s, ?4)
                        ELSE NULL
                    END,
                    probe_timed_out_at_epoch_s = NULL,
                    probe_backoff_until_epoch_s = NULL,
                    probe_timeout_count = 0,
                    probe_failures = 0,
                    catchup_retry_after_epoch_s = NULL,
                    catchup_fail_count = 0,
                    last_catchup_at_epoch_s = ?4,
                    last_catchup_op_head = ?5
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?6
                "#,
                params![
                    repo,
                    workspace_id,
                    health.as_str(),
                    now_epoch_s,
                    op_head,
                    WorkspaceState::Free.as_str(),
                ],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }

    /// Persist a failed catch-up attempt with exponential retry
    /// (`initial_retry_secs * 2^(streak-1)`, capped at `max_retry_secs`) so
    /// the next pass and the urgent trigger skip this workspace until then.
    pub fn record_workspace_catchup_failed(
        &self,
        repo: &str,
        workspace_id: &str,
        now_epoch_s: i64,
        initial_retry_secs: i64,
        max_retry_secs: i64,
    ) -> Result<Option<WorkspaceCatchupRetry>, CubeError> {
        let current_count: Option<i64> = self
            .connection
            .query_row(
                r#"
                SELECT catchup_fail_count
                FROM workspaces
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?3
                "#,
                params![repo, workspace_id, WorkspaceState::Free.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(CubeError::Storage)?;

        let Some(current_count) = current_count else {
            return Ok(None);
        };

        let next_count = current_count.max(0).saturating_add(1);
        let shift = (next_count - 1).clamp(0, 16) as u32;
        let base = initial_retry_secs.max(1);
        let cap = max_retry_secs.max(base);
        let retry_secs = base.saturating_mul(1_i64 << shift).min(cap);
        let retry_after_epoch_s = now_epoch_s.saturating_add(retry_secs);

        self.connection
            .execute(
                r#"
                UPDATE workspaces
                SET
                    catchup_retry_after_epoch_s = ?3,
                    catchup_fail_count = ?4
                WHERE repo = ?1 AND workspace_id = ?2 AND state = ?5
                "#,
                params![
                    repo,
                    workspace_id,
                    retry_after_epoch_s,
                    next_count,
                    WorkspaceState::Free.as_str(),
                ],
            )
            .map_err(CubeError::Storage)?;

        Ok(Some(WorkspaceCatchupRetry {
            retry_after_epoch_s,
            fail_count: next_count,
        }))
    }

    /// Current catch-up fail-backoff for `(repo, workspace_id)`, if any.
    pub fn get_workspace_catchup_retry(
        &self,
        repo: &str,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceCatchupRetry>, CubeError> {
        let row: Option<(Option<i64>, i64)> = self
            .connection
            .query_row(
                r#"
                SELECT catchup_retry_after_epoch_s, catchup_fail_count
                FROM workspaces
                WHERE repo = ?1 AND workspace_id = ?2
                "#,
                params![repo, workspace_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(CubeError::Storage)?;
        Ok(row.and_then(|(retry_after, fail_count)| {
            retry_after.map(|retry_after_epoch_s| WorkspaceCatchupRetry {
                retry_after_epoch_s,
                fail_count,
            })
        }))
    }

    /// Advance `last_catchup_at_epoch_s` when the shared store's single
    /// operation head has not changed since the workspace's previous catch-up,
    /// avoiding redundant `jj status` spawns on quiet repositories.
    pub fn touch_workspace_catchup_timestamp(
        &self,
        repo: &str,
        workspace_id: &str,
        now_epoch_s: i64,
        op_head: &str,
    ) -> Result<bool, CubeError> {
        let updated = self
            .connection
            .execute(
                r#"
                UPDATE workspaces
                SET last_catchup_at_epoch_s = ?3
                WHERE repo = ?1
                  AND workspace_id = ?2
                  AND state = ?4
                  AND last_catchup_op_head = ?5
                "#,
                params![repo, workspace_id, now_epoch_s, WorkspaceState::Free.as_str(), op_head,],
            )
            .map_err(CubeError::Storage)?;
        Ok(updated > 0)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::metadata::{RepoRecord, WorkspaceCandidate};
    use crate::store::{CleanupResult, CleanupStatus, Store};

    fn open_store() -> (TempDir, Store) {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = Store::open_at(tempdir.path().join("state.db")).expect("store");
        (tempdir, store)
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
            Some(CleanupStatus::Running)
        );

        store
            .finish_workspace_cleanup("mono", "mono-agent-001", CleanupResult::Failed, 100, 110)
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
            Some(CleanupStatus::Failed)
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
            Some(CleanupStatus::Failed)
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
            Some(CleanupStatus::Catchup)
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
            .finish_workspace_cleanup("mono", "mono-agent-001", CleanupResult::Skipped, 100, 110)
            .expect("skipped cleanup finish");
        assert_eq!(
            store
                .get_workspace_cleanup_status("mono", "mono-agent-001")
                .expect("status"),
            Some(CleanupStatus::Catchup),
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
