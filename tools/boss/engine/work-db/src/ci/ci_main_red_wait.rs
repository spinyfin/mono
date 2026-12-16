//! Durable tracking for CI-fix revisions and PRs waiting for `main` to pass a
//! failing required check before resuming.
//!
//! When a CI-fix worker reproduces a failure on unmodified `main` and declares
//! `--main-red-commit` / `--main-red-check` on `boss propose done --outcome
//! blocked`, the completion handler verifies the claim against `main`'s own CI
//! status. Only when `main` is actually red for that check does this module
//! transition the revision into `blocked: waiting_main_ci`, refund the CI-fix
//! attempt budget, and record the failing `main` build link. The failed
//! execution and work run remain recorded as `failed` (never hidden or
//! suppressed).
//!
//! While `main` remains red for `(repo_slug, check_name)`, PRs whose only
//! failing check is that check are recorded here as waiting without spawning a
//! duplicate CI-fix revision. When a later `main` build passes `check_name`,
//! [`WorkDb::resolve_main_red_waits_for_check`] marks the waits resolved,
//! auto-redispatches waiting revisions with a fresh `Ready` execution (so they
//! rebase onto the new green `main`), and moves held parent PRs back to
//! `in_review`.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use boss_protocol::{
    BLOCKED_REASON_WAITING_MAIN_CI, CREATED_VIA_CI_FIX_PREFIX, CreateExecutionInput, ExecutionKind, ExecutionStatus,
    MainRedClaim, ProposalKind, ProposalState, Task, TaskStatus, WorkExecution,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261214_0730_ci_main_red_waits";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_main_red_waits (
            id                      TEXT PRIMARY KEY,
            work_item_id            TEXT NOT NULL,
            parent_work_item_id     TEXT NOT NULL,
            revision_task_id        TEXT,
            remediation_attempt_id  TEXT,
            repo_slug               TEXT NOT NULL,
            check_name              TEXT NOT NULL,
            claimed_main_sha        TEXT NOT NULL,
            failing_main_sha        TEXT NOT NULL,
            failing_main_build_url  TEXT,
            status                  TEXT NOT NULL DEFAULT 'waiting',
            created_at              TEXT NOT NULL,
            updated_at              TEXT NOT NULL,
            resolved_at             TEXT,
            resolved_main_sha       TEXT,
            resolved_main_build_url TEXT,
            resume_execution_id     TEXT,
            probe_error_count       INTEGER NOT NULL DEFAULT 0,
            unreadable_since        TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_ci_main_red_waits_active_check
             ON ci_main_red_waits(status, repo_slug, check_name);
         CREATE INDEX IF NOT EXISTS idx_ci_main_red_waits_work_item
             ON ci_main_red_waits(work_item_id, status);
         CREATE INDEX IF NOT EXISTS idx_ci_main_red_waits_parent
             ON ci_main_red_waits(parent_work_item_id, status);",
    )?;
    Ok(())
}

/// One durable wait record linking a waiting CI-fix revision (or held parent
/// PR) to the failing check and build on `main`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiMainRedWait {
    pub id: String,
    pub work_item_id: String,
    pub parent_work_item_id: String,
    pub revision_task_id: Option<String>,
    pub remediation_attempt_id: Option<String>,
    pub repo_slug: String,
    pub check_name: String,
    pub claimed_main_sha: String,
    pub failing_main_sha: String,
    pub failing_main_build_url: Option<String>,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub resolved_at: Option<String>,
    pub resolved_main_sha: Option<String>,
    pub resolved_main_build_url: Option<String>,
    pub resume_execution_id: Option<String>,
    pub probe_error_count: i64,
    pub unreadable_since: Option<String>,
}

/// Result of resolving one `ci_main_red_waits` row when a later `main` build
/// passes the waited-on check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMainRedWake {
    pub wait: CiMainRedWait,
    pub product_id: String,
    pub redispatched_revision_id: Option<String>,
    pub unblocked_parent_id: Option<String>,
}

fn map_wait_row(row: &Row<'_>) -> rusqlite::Result<CiMainRedWait> {
    Ok(CiMainRedWait {
        id: row.get(0)?,
        work_item_id: row.get(1)?,
        parent_work_item_id: row.get(2)?,
        revision_task_id: row.get(3)?,
        remediation_attempt_id: row.get(4)?,
        repo_slug: row.get(5)?,
        check_name: row.get(6)?,
        claimed_main_sha: row.get(7)?,
        failing_main_sha: row.get(8)?,
        failing_main_build_url: row.get(9)?,
        status: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        resolved_at: row.get(13)?,
        resolved_main_sha: row.get(14)?,
        resolved_main_build_url: row.get(15)?,
        resume_execution_id: row.get(16)?,
        probe_error_count: row.get(17)?,
        unreadable_since: row.get(18)?,
    })
}

const WAIT_SELECT_COLS: &str = "id, work_item_id, parent_work_item_id, revision_task_id, \
    remediation_attempt_id, repo_slug, check_name, claimed_main_sha, failing_main_sha, \
    failing_main_build_url, status, created_at, updated_at, resolved_at, resolved_main_sha, \
    resolved_main_build_url, resume_execution_id, probe_error_count, unreadable_since";

const ACTIVE_WAIT_TASK_FILTER: &str = "status = 'waiting'
            AND EXISTS (
                SELECT 1 FROM tasks t
                 WHERE t.id = ci_main_red_waits.work_item_id
                   AND t.deleted_at IS NULL
                   AND t.status = 'blocked'
                   AND t.blocked_reason = 'waiting_main_ci'
            )";

/// Consecutive GitHub probe errors before waiting items fall back to the
/// ordinary owner-question / worker-failed path. One transient error is
/// tolerated.
pub(crate) const MAIN_RED_PROBE_ERROR_LIMIT: i64 = 2;
/// Seconds a check may stay unreadable or unobserved before the same fallback.
pub(crate) const MAIN_RED_UNREADABLE_SECS: i64 = 15 * 60;

fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Validate that a `run_done` declaration carrying `main_red` comes from a live
/// CI-fix revision execution.
pub(crate) fn validate_claim_for_execution(conn: &Connection, execution: &WorkExecution) -> Result<()> {
    ensure!(
        execution.kind == ExecutionKind::RevisionImplementation,
        "main-red claim (`--main-red-commit` / `--main-red-check`) is only valid on a CI-fix revision"
    );
    ensure!(execution.status.is_live(), "main-red claim requires a live execution");
    let task = query_task(conn, &execution.work_item_id)?.context("task missing")?;
    let is_ci_fix = task.created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX)
        || conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ci_remediations WHERE revision_task_id = ?1)",
                [&task.id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false);
    ensure!(
        is_ci_fix,
        "main-red claim (`--main-red-commit` / `--main-red-check`) is only valid on a CI-fix revision"
    );
    Ok(())
}

/// True when `work_item_id` (or a child revision of it) currently has an active
/// `'waiting'` `ci_main_red_waits` row.
pub(crate) fn has_active_wait_for_item_in_tx(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM ci_main_red_waits
              WHERE status = 'waiting'
                AND (work_item_id = ?1 OR parent_work_item_id = ?1)
                AND EXISTS (
                    SELECT 1 FROM tasks t
                     WHERE t.id = ci_main_red_waits.work_item_id
                       AND t.deleted_at IS NULL
                       AND t.status = 'blocked'
                       AND t.blocked_reason = 'waiting_main_ci'
                )
         )",
        [work_item_id],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// Batched lookup of active `'waiting'` rows keyed by `work_item_id` for
/// [`crate::status_reason::attach`]. Runs zero queries when `ids` is empty.
pub(crate) fn active_waits_by_work_item(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, CiMainRedWait>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let json_ids = serde_json::to_string(ids)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {WAIT_SELECT_COLS}
           FROM ci_main_red_waits
          WHERE status = 'waiting'
            AND work_item_id IN (SELECT value FROM json_each(?1))
          ORDER BY created_at DESC, id DESC"
    ))?;
    let rows = stmt.query_map([json_ids], map_wait_row)?;
    let mut map = HashMap::new();
    for row in rows {
        let wait = row?;
        map.entry(wait.work_item_id.clone()).or_insert(wait);
    }
    Ok(map)
}

/// Clear any active `'waiting'` rows for `parent_work_item_id` (and any of its
/// child revisions) inside an existing transaction, e.g. when PR CI turns green
/// or the PR merges/closes.
pub(crate) fn clear_for_parent_in_tx(conn: &Connection, parent_work_item_id: &str) -> Result<bool> {
    let now = now_string();
    let changed = conn.execute(
        "UPDATE ci_main_red_waits
            SET status = 'cleared',
                resolved_at = ?2,
                updated_at = ?2
          WHERE status = 'waiting'
            AND (parent_work_item_id = ?1 OR work_item_id = ?1)",
        params![parent_work_item_id, now],
    )?;
    Ok(changed > 0)
}

fn find_spawning_ci_remediation_id(conn: &Connection, revision: &Task) -> Result<Option<String>> {
    let by_fk: Option<String> = conn
        .query_row(
            "SELECT id FROM ci_remediations
              WHERE revision_task_id = ?1
              ORDER BY created_at DESC, id DESC
              LIMIT 1",
            [&revision.id],
            |row| row.get(0),
        )
        .optional()?;
    if by_fk.is_some() {
        return Ok(by_fk);
    }
    let Some(id) = revision
        .created_via
        .strip_prefix(CREATED_VIA_CI_FIX_PREFIX)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    conn.query_row("SELECT id FROM ci_remediations WHERE id = ?1", [id], |row| row.get(0))
        .optional()
        .map_err(Into::into)
}

fn repo_slug_from_task_or_root(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    let task = query_task(conn, work_item_id)?;
    let root = get_chain_root_task(conn, work_item_id)?;
    let pr_url = task
        .as_ref()
        .and_then(|t| t.pr_url.as_deref())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            root.as_ref()
                .and_then(|r| r.pr_url.as_deref())
                .filter(|s| !s.trim().is_empty())
        });
    if let Some(url) = pr_url
        && let Some(slug) = boss_github::pr_url::repo_from_pr_url(url)
    {
        return Ok(Some(slug.to_ascii_lowercase()));
    }
    if let Some(remote) = resolve_repo_for_work_item(conn, work_item_id)?
        && let Some(slug) = boss_github::pr_url::parse_product_slug(&remote)
    {
        return Ok(Some(slug));
    }
    Ok(None)
}

fn can_resume_waiting_revision(task: &Task) -> bool {
    task.deleted_at.is_none()
        && !task.is_parked()
        && !task.deferred
        && !task.human_driven
        && task.status == TaskStatus::Blocked
        && task.blocked_reason.as_deref() == Some(BLOCKED_REASON_WAITING_MAIN_CI)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read the structured [`MainRedClaim`] and summary from the latest applied
    /// `run_done` declaration on `execution_id`, if any.
    pub fn execution_main_red_claim(&self, execution_id: &str) -> Result<Option<(MainRedClaim, String)>> {
        let conn = self.connect()?;
        let payload_json: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM worker_proposals
                  WHERE execution_id = ?1
                    AND kind = ?2
                    AND state = ?3
                  ORDER BY id DESC
                  LIMIT 1",
                params![
                    execution_id,
                    ProposalKind::RunDone.as_str(),
                    ProposalState::Applied.as_str()
                ],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload_json) = payload_json else {
            return Ok(None);
        };
        let Some(claim) = boss_protocol::run_done_main_red_claim(&payload_json) else {
            return Ok(None);
        };
        let summary = serde_json::from_str::<serde_json::Value>(&payload_json)
            .ok()
            .and_then(|v| v.get("summary").and_then(|s| s.as_str()).map(str::to_owned))
            .unwrap_or_default();
        Ok(Some((claim, summary)))
    }

    /// Resolve `owner/repo` for `work_item_id` from its (or chain root's) PR
    /// URL or product repository remote URL.
    pub fn repo_slug_for_work_item(&self, work_item_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        repo_slug_from_task_or_root(&conn, work_item_id)
    }

    /// Return the latest active `'waiting'` record for `(repo_slug, check_name)`,
    /// if `main` is currently tracked as red for that check.
    pub fn active_main_red_for_check(&self, repo_slug: &str, check_name: &str) -> Result<Option<CiMainRedWait>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!(
                "SELECT {WAIT_SELECT_COLS}
                   FROM ci_main_red_waits
                  WHERE {ACTIVE_WAIT_TASK_FILTER}
                    AND LOWER(repo_slug) = LOWER(?1)
                    AND check_name = ?2
                  ORDER BY created_at DESC, id DESC
                  LIMIT 1"
            ),
            params![repo_slug, check_name],
            map_wait_row,
        )
        .optional()
        .map_err(Into::into)
    }

    /// List all currently active `'waiting'` main-red wait rows.
    pub fn list_active_main_red_waits(&self) -> Result<Vec<CiMainRedWait>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {WAIT_SELECT_COLS}
               FROM ci_main_red_waits
              WHERE {ACTIVE_WAIT_TASK_FILTER}
              ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], map_wait_row)?;
        collect_rows(rows)
    }

    /// The `'resolved'` wait whose resume execution is `execution_id`, if any.
    /// Only that dispatch is told `main` went green; later revisions on the
    /// same PR do not inherit the notice.
    pub fn resolved_main_red_wait_for_resume_execution(&self, execution_id: &str) -> Result<Option<CiMainRedWait>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!(
                "SELECT {WAIT_SELECT_COLS}
                   FROM ci_main_red_waits
                  WHERE status = 'resolved'
                    AND resume_execution_id = ?1
                  LIMIT 1"
            ),
            [execution_id],
            map_wait_row,
        )
        .optional()
        .map_err(Into::into)
    }

    /// True when this repo/check recently fell back because main CI was
    /// unreadable, so new PRs must not be admitted into a silent wait.
    pub fn main_red_admit_blocked(&self, repo_slug: &str, check_name: &str) -> Result<bool> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM ci_main_red_waits
                  WHERE status = 'unreadable'
                    AND LOWER(repo_slug) = LOWER(?1)
                    AND check_name = ?2
             )",
            params![repo_slug, check_name],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Record a verified main-red wait for a CI-fix revision execution:
    /// - marks the execution and latest work_run `failed` (preserving the
    ///   failed attempt in history without suppressing or hiding it);
    /// - refunds the CI-fix attempt's budget charge (`consumes_budget = 0`,
    ///   `tasks.ci_attempts_used = MAX(0, ci_attempts_used - 1)`);
    /// - inserts an active `'waiting'` row in `ci_main_red_waits`;
    /// - moves the revision to `blocked: waiting_main_ci` (`main red: <check>`)
    ///   without creating an owner question or `worker_failed` park.
    pub fn record_main_red_wait(
        &self,
        execution_id: &str,
        claim: &MainRedClaim,
        repo_slug: &str,
        failing_main_sha: &str,
        failing_main_build_url: Option<&str>,
        summary: &str,
    ) -> Result<Option<WorkerFailureCompletion>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            return Ok(None);
        }
        ensure!(execution.status.is_live(), "main-red wait requires a live execution");

        let now = now_string();
        let short = short_sha(failing_main_sha);
        let failure_text = if summary.trim().is_empty() {
            format!("Waiting for main to pass {} ({short})", claim.check_name)
        } else {
            format!(
                "Waiting for main to pass {} ({short}): {}",
                claim.check_name,
                summary.trim()
            )
        };

        // Keep the failed attempt visible in execution and work_run history.
        tx.execute(
            "UPDATE work_executions
                SET status = 'failed',
                    terminal_cause = 'waiting_main_ci',
                    finished_at = ?2,
                    last_error = ?3,
                    cube_lease_id = NULL,
                    cube_workspace_id = NULL,
                    workspace_path = NULL
              WHERE id = ?1",
            params![execution_id, now, failure_text],
        )?;
        tx.execute(
            "UPDATE work_runs
                SET status = 'failed',
                    result_summary = ?3,
                    finished_at = COALESCE(finished_at, ?2)
              WHERE execution_id = ?1
                AND id = (
                    SELECT id FROM work_runs
                     WHERE execution_id = ?1
                     ORDER BY created_at DESC, id DESC
                     LIMIT 1
                )",
            params![execution_id, now, failure_text],
        )?;

        let mut pending = PendingEvents::new();
        if let Some(revision) = query_task(&tx, &execution.work_item_id)? {
            let parent_id = get_chain_root_task(&tx, &revision.id)?
                .map(|r| r.id)
                .or_else(|| revision.parent_task_id.clone())
                .unwrap_or_else(|| revision.id.clone());

            // Refund the CI-fix budget charge so a verified main-red failure
            // never consumes the PR's CI-fix attempt budget. Keep the ledger
            // row `pending` so reconcile does not treat it as a retired failure.
            let attempt_id = find_spawning_ci_remediation_id(&tx, &revision)?;
            if let Some(ref attempt_id) = attempt_id {
                let refunded = tx.execute(
                    "UPDATE ci_remediations
                        SET consumes_budget = 0
                      WHERE id = ?1 AND consumes_budget != 0",
                    [attempt_id],
                )?;
                if refunded > 0 {
                    tx.execute(
                        "UPDATE tasks
                            SET ci_attempts_used = MAX(0, ci_attempts_used - 1)
                          WHERE id = ?1",
                        [&parent_id],
                    )?;
                }
            }

            // Supersede any earlier active wait on the same revision and record the new one.
            tx.execute(
                "UPDATE ci_main_red_waits
                    SET status = 'superseded', resolved_at = ?2, updated_at = ?2
                  WHERE work_item_id = ?1 AND status = 'waiting'",
                params![revision.id, now],
            )?;
            let wait_id = next_id("cmw");
            tx.execute(
                "INSERT INTO ci_main_red_waits (
                    id, work_item_id, parent_work_item_id, revision_task_id,
                    remediation_attempt_id, repo_slug, check_name,
                    claimed_main_sha, failing_main_sha, failing_main_build_url,
                    status, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'waiting', ?11, ?11)",
                params![
                    wait_id,
                    revision.id,
                    parent_id,
                    revision.id,
                    attempt_id,
                    repo_slug.to_ascii_lowercase(),
                    claim.check_name,
                    claim.main_commit,
                    failing_main_sha,
                    failing_main_build_url,
                    now,
                ],
            )?;

            let wait_detail = format!("main red: {}", claim.check_name);
            crate::task_status_audit::execute(
                &tx,
                "record_main_red_wait",
                "engine",
                "UPDATE tasks
                    SET status = 'blocked',
                        blocked_reason = ?2,
                        blocked_detail = ?3,
                        autostart = 1,
                        last_status_actor = 'engine',
                        updated_at = ?4
                  WHERE id = ?1",
                params![revision.id, BLOCKED_REASON_WAITING_MAIN_CI, wait_detail, now],
            )?;
            stage_task_board_change(&mut pending, &tx, &revision.id)?;
            if parent_id != revision.id {
                stage_task_board_change(&mut pending, &tx, &parent_id)?;
            }
        }

        let task = query_task(&tx, &execution.work_item_id)?;
        let updated = query_execution(&tx, execution_id).require("execution", execution_id)?;
        stage_execution_terminal(&mut pending, &tx, execution_id, &execution.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(WorkerFailureCompletion {
            attentions: Vec::new(),
            execution: updated,
            work_item: task.map(task_to_item),
            released_lease_id: execution.cube_lease_id,
            released_workspace_id: execution.cube_workspace_id,
        }))
    }

    /// Record a waiting state directly on a parent PR when `main` is already
    /// known-red for its only failing check, suppressing a duplicate CI-fix
    /// revision spawn. Returns `true` when the task/wait state changed.
    pub fn record_parent_main_red_wait(
        &self,
        parent_work_item_id: &str,
        repo_slug: &str,
        check_name: &str,
        failing_main_sha: &str,
        failing_main_build_url: Option<&str>,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(task) = query_task(&tx, parent_work_item_id)? else {
            return Ok(false);
        };
        if task.deleted_at.is_some() || task.is_parked() {
            return Ok(false);
        }
        // Respect higher-priority blocks (dependency, merge_conflict, etc.).
        let eligible_status = task.status == TaskStatus::InReview
            || (task.status == TaskStatus::Blocked
                && matches!(
                    task.blocked_reason.as_deref(),
                    Some("ci_failure") | Some(BLOCKED_REASON_WAITING_MAIN_CI)
                ));
        if !eligible_status {
            return Ok(false);
        }

        let now = now_string();
        let existing: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT id, failing_main_sha, failing_main_build_url
                   FROM ci_main_red_waits
                  WHERE work_item_id = ?1
                    AND revision_task_id IS NULL
                    AND status = 'waiting'
                    AND LOWER(repo_slug) = LOWER(?2)
                    AND check_name = ?3
                  LIMIT 1",
                params![parent_work_item_id, repo_slug, check_name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        let mut changed = false;
        if let Some((existing_id, old_sha, old_url)) = existing {
            if old_sha != failing_main_sha || old_url.as_deref() != failing_main_build_url {
                tx.execute(
                    "UPDATE ci_main_red_waits
                        SET failing_main_sha = ?2,
                            failing_main_build_url = ?3,
                            updated_at = ?4
                      WHERE id = ?1",
                    params![existing_id, failing_main_sha, failing_main_build_url, now],
                )?;
                changed = true;
            }
        } else {
            tx.execute(
                "UPDATE ci_main_red_waits
                    SET status = 'superseded', resolved_at = ?2, updated_at = ?2
                  WHERE work_item_id = ?1 AND revision_task_id IS NULL AND status = 'waiting'",
                params![parent_work_item_id, now],
            )?;
            let wait_id = next_id("cmw");
            tx.execute(
                "INSERT INTO ci_main_red_waits (
                    id, work_item_id, parent_work_item_id, revision_task_id,
                    remediation_attempt_id, repo_slug, check_name,
                    claimed_main_sha, failing_main_sha, failing_main_build_url,
                    status, created_at, updated_at
                 ) VALUES (?1, ?2, ?2, NULL, NULL, ?3, ?4, ?5, ?5, ?6, 'waiting', ?7, ?7)",
                params![
                    wait_id,
                    parent_work_item_id,
                    repo_slug.to_ascii_lowercase(),
                    check_name,
                    failing_main_sha,
                    failing_main_build_url,
                    now,
                ],
            )?;
            changed = true;
        }

        let wait_detail = format!("main red: {check_name}");
        let needs_task_update = task.status != TaskStatus::Blocked
            || task.blocked_reason.as_deref() != Some(BLOCKED_REASON_WAITING_MAIN_CI)
            || task.blocked_detail.as_deref() != Some(wait_detail.as_str());
        if needs_task_update {
            crate::task_status_audit::execute(
                &tx,
                "record_parent_main_red_wait",
                "engine",
                "UPDATE tasks
                    SET status = 'blocked',
                        blocked_reason = ?2,
                        blocked_detail = ?3,
                        last_status_actor = 'engine',
                        updated_at = ?4
                  WHERE id = ?1",
                params![parent_work_item_id, BLOCKED_REASON_WAITING_MAIN_CI, wait_detail, now],
            )?;
            changed = true;
        }

        if changed {
            let mut pending = PendingEvents::new();
            stage_task_board_change(&mut pending, &tx, parent_work_item_id)?;
            commit_and_publish(tx, pending, &self.event_bus)?;
        }
        Ok(changed)
    }

    /// Refresh the stored failing `main` commit and build URL on active waits
    /// when a newer failing build lands on `main` for the same check.
    pub fn refresh_main_red_failing_build(
        &self,
        repo_slug: &str,
        check_name: &str,
        failing_main_sha: &str,
        failing_main_build_url: Option<&str>,
    ) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE ci_main_red_waits
                SET failing_main_sha = ?3,
                    failing_main_build_url = COALESCE(?4, failing_main_build_url),
                    updated_at = ?5
              WHERE status = 'waiting'
                AND LOWER(repo_slug) = LOWER(?1)
                AND check_name = ?2
                AND (failing_main_sha != ?3
                     OR COALESCE(failing_main_build_url, '') != COALESCE(?4, COALESCE(failing_main_build_url, '')))",
            params![repo_slug, check_name, failing_main_sha, failing_main_build_url, now],
        )?;
        if rows > 0 {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT work_item_id, parent_work_item_id
                   FROM ci_main_red_waits
                  WHERE status = 'waiting'
                    AND LOWER(repo_slug) = LOWER(?1)
                    AND check_name = ?2",
            )?;
            let ids: Vec<(String, String)> = stmt
                .query_map(params![repo_slug, check_name], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            let mut pending = PendingEvents::new();
            for (item_id, parent_id) in ids {
                stage_task_board_change(&mut pending, &tx, &item_id)?;
                if parent_id != item_id {
                    stage_task_board_change(&mut pending, &tx, &parent_id)?;
                }
            }
            commit_and_publish(tx, pending, &self.event_bus)?;
        }
        Ok(rows)
    }

    /// Resolve every active wait for `(repo_slug, check_name)` once a later
    /// `main` build passes `check_name`:
    /// - waiting CI-fix revisions move to `todo` (`autostart = 1`) with a fresh
    ///   `Ready` `RevisionImplementation` execution (clean workspace, no dirty
    ///   carry-over, so the worker rebases onto the new green `main`);
    /// - parent PRs held at `blocked: waiting_main_ci` without a spawned
    ///   revision move back to `in_review` so the merge poller immediately
    ///   re-evaluates them.
    pub fn resolve_main_red_waits_for_check(
        &self,
        repo_slug: &str,
        check_name: &str,
        green_main_sha: &str,
        green_build_url: Option<&str>,
    ) -> Result<Vec<ResolvedMainRedWake>> {
        self.resolve_main_red_waits(repo_slug, check_name, green_main_sha, green_build_url, None)
    }

    /// Resolve one waiting row (or every waiting row for the check when
    /// `wait_id` is `None`) once a later `main` build passes `check_name`.
    pub fn resolve_main_red_waits(
        &self,
        repo_slug: &str,
        check_name: &str,
        green_main_sha: &str,
        green_build_url: Option<&str>,
        wait_id: Option<&str>,
    ) -> Result<Vec<ResolvedMainRedWake>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let waits: Vec<CiMainRedWait> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {WAIT_SELECT_COLS}
                   FROM ci_main_red_waits
                  WHERE status = 'waiting'
                    AND LOWER(repo_slug) = LOWER(?1)
                    AND check_name = ?2
                    AND (?3 IS NULL OR id = ?3)
                  ORDER BY created_at ASC, id ASC"
            ))?;
            let rows = stmt.query_map(params![repo_slug, check_name, wait_id], map_wait_row)?;
            collect_rows(rows)?
        };
        if waits.is_empty() {
            return Ok(Vec::new());
        }

        let now = now_string();
        tx.execute(
            "UPDATE ci_main_red_waits
                SET status = 'resolved',
                    resolved_at = ?3,
                    updated_at = ?3,
                    resolved_main_sha = ?4,
                    resolved_main_build_url = ?5
              WHERE status = 'waiting'
                AND LOWER(repo_slug) = LOWER(?1)
                AND check_name = ?2
                AND (?6 IS NULL OR id = ?6)",
            params![repo_slug, check_name, now, green_main_sha, green_build_url, wait_id],
        )?;

        let mut pending = PendingEvents::new();
        let mut wakes = Vec::with_capacity(waits.len());
        for mut wait in waits {
            wait.status = "resolved".to_owned();
            wait.resolved_at = Some(now.clone());
            wait.updated_at = now.clone();
            wait.resolved_main_sha = Some(green_main_sha.to_owned());
            wait.resolved_main_build_url = green_build_url.map(str::to_owned);

            let mut product_id = String::new();
            let mut redispatched_revision_id = None;
            let mut unblocked_parent_id = None;

            if let Some(ref rev_id) = wait.revision_task_id {
                if let Some(rev) = query_task(&tx, rev_id)? {
                    product_id = rev.product_id.clone();
                    if can_resume_waiting_revision(&rev) {
                        crate::task_status_audit::execute(
                            &tx,
                            "resolve_main_red_waits_for_check",
                            "engine",
                            "UPDATE tasks
                                SET status = 'todo',
                                    blocked_reason = NULL,
                                    blocked_detail = NULL,
                                    autostart = 1,
                                    last_status_actor = 'engine',
                                    updated_at = ?2
                              WHERE id = ?1",
                            params![rev.id, now],
                        )?;
                        let has_live_exec = query_latest_execution_for_work_item(&tx, &rev.id)?
                            .is_some_and(|exec| !exec.status.is_terminal());
                        if !has_live_exec && let Some(repo_remote_url) = resolve_repo_for_work_item(&tx, &rev.id)? {
                            let pr_url = get_chain_root_task(&tx, &rev.id)?
                                .and_then(|root| root.pr_url)
                                .filter(|u| !u.is_empty());
                            let resume = insert_execution(
                                &tx,
                                CreateExecutionInput::builder()
                                    .work_item_id(&rev.id)
                                    .kind(ExecutionKind::RevisionImplementation)
                                    .status(ExecutionStatus::Ready)
                                    .repo_remote_url(repo_remote_url)
                                    .allow_dirty(false)
                                    .prefer_is_soft(false)
                                    .maybe_pr_url(pr_url)
                                    .build(),
                            )?;
                            tx.execute(
                                "UPDATE ci_main_red_waits SET resume_execution_id = ?2 WHERE id = ?1",
                                params![wait.id, resume.id],
                            )?;
                            wait.resume_execution_id = Some(resume.id);
                        }
                        redispatched_revision_id = Some(rev.id.clone());
                        stage_task_board_change(&mut pending, &tx, &rev.id)?;
                    }
                }
                if wait.parent_work_item_id != *rev_id
                    && let Some(parent) = query_task(&tx, &wait.parent_work_item_id)?
                {
                    if product_id.is_empty() {
                        product_id = parent.product_id.clone();
                    }
                    if parent.status == TaskStatus::Blocked
                        && parent.blocked_reason.as_deref() == Some(BLOCKED_REASON_WAITING_MAIN_CI)
                        && parent.deleted_at.is_none()
                        && !parent.is_parked()
                    {
                        crate::task_status_audit::execute(
                            &tx,
                            "resolve_main_red_waits_for_check",
                            "engine",
                            "UPDATE tasks
                                SET status = 'in_review',
                                    blocked_reason = NULL,
                                    blocked_detail = NULL,
                                    last_status_actor = 'engine',
                                    updated_at = ?2
                              WHERE id = ?1",
                            params![parent.id, now],
                        )?;
                        unblocked_parent_id = Some(parent.id.clone());
                    }
                    stage_task_board_change(&mut pending, &tx, &parent.id)?;
                }
            } else if let Some(parent) = query_task(&tx, &wait.parent_work_item_id)? {
                product_id = parent.product_id.clone();
                if parent.status == TaskStatus::Blocked
                    && parent.blocked_reason.as_deref() == Some(BLOCKED_REASON_WAITING_MAIN_CI)
                    && parent.deleted_at.is_none()
                    && !parent.is_parked()
                {
                    crate::task_status_audit::execute(
                        &tx,
                        "resolve_main_red_waits_for_check",
                        "engine",
                        "UPDATE tasks
                            SET status = 'in_review',
                                blocked_reason = NULL,
                                blocked_detail = NULL,
                                last_status_actor = 'engine',
                                updated_at = ?2
                          WHERE id = ?1",
                        params![parent.id, now],
                    )?;
                    unblocked_parent_id = Some(parent.id.clone());
                    stage_task_board_change(&mut pending, &tx, &parent.id)?;
                }
            }

            wakes.push(ResolvedMainRedWake {
                wait,
                product_id,
                redispatched_revision_id,
                unblocked_parent_id,
            });
        }

        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(wakes)
    }

    /// Clear any active `'waiting'` rows for `parent_work_item_id` (and move a
    /// `blocked: waiting_main_ci` parent back to `in_review` when requested).
    pub fn clear_main_red_waits_for_parent(&self, parent_work_item_id: &str, unblock_parent: bool) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cleared = clear_for_parent_in_tx(&tx, parent_work_item_id)?;
        let mut unblocked = false;
        if unblock_parent
            && let Some(task) = query_task(&tx, parent_work_item_id)?
            && task.status == TaskStatus::Blocked
            && task.blocked_reason.as_deref() == Some(BLOCKED_REASON_WAITING_MAIN_CI)
        {
            let now = now_string();
            crate::task_status_audit::execute(
                &tx,
                "clear_main_red_waits_for_parent",
                "engine",
                "UPDATE tasks
                    SET status = 'in_review',
                        blocked_reason = NULL,
                        blocked_detail = NULL,
                        last_status_actor = 'engine',
                        updated_at = ?2
                  WHERE id = ?1",
                params![parent_work_item_id, now],
            )?;
            unblocked = true;
        }
        if cleared || unblocked {
            let mut pending = PendingEvents::new();
            stage_task_board_change(&mut pending, &tx, parent_work_item_id)?;
            commit_and_publish(tx, pending, &self.event_bus)?;
        }
        Ok(cleared || unblocked)
    }

    /// Record a probe error or unobserved check against waiting rows. Returns
    /// `true` when the consecutive-error or unreadable-duration bound has been
    /// reached and waiting items should fall back to the owner-question path.
    pub fn note_main_ci_unreadable(&self, repo_slug: &str, check_name: &str, is_error: bool) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let error_delta: i64 = if is_error { 1 } else { 0 };
        tx.execute(
            "UPDATE ci_main_red_waits
                SET probe_error_count = probe_error_count + ?4,
                    unreadable_since = COALESCE(unreadable_since, ?3),
                    updated_at = ?3
              WHERE status = 'waiting'
                AND LOWER(repo_slug) = LOWER(?1)
                AND check_name = ?2",
            params![repo_slug, check_name, now, error_delta],
        )?;
        let now_secs: i64 = now.parse().unwrap_or(0);
        let bound: bool = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM ci_main_red_waits
                  WHERE status = 'waiting'
                    AND LOWER(repo_slug) = LOWER(?1)
                    AND check_name = ?2
                    AND (
                        probe_error_count >= ?3
                        OR (
                            unreadable_since IS NOT NULL
                            AND CAST(unreadable_since AS INTEGER) > 0
                            AND (?4 - CAST(unreadable_since AS INTEGER)) >= ?5
                        )
                    )
             )",
            params![
                repo_slug,
                check_name,
                MAIN_RED_PROBE_ERROR_LIMIT,
                now_secs,
                MAIN_RED_UNREADABLE_SECS
            ],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(bound)
    }

    /// Reset probe-error counters after a live Failing or Passing observation
    /// and lift the unreadable admit-block for this check.
    pub fn clear_main_ci_unreadable(&self, repo_slug: &str, check_name: &str) -> Result<()> {
        let conn = self.connect()?;
        let now = now_string();
        conn.execute(
            "UPDATE ci_main_red_waits
                SET probe_error_count = 0,
                    unreadable_since = NULL,
                    updated_at = ?3
              WHERE status = 'waiting'
                AND LOWER(repo_slug) = LOWER(?1)
                AND check_name = ?2",
            params![repo_slug, check_name, now],
        )?;
        conn.execute(
            "UPDATE ci_main_red_waits
                SET status = 'cleared',
                    resolved_at = ?3,
                    updated_at = ?3
              WHERE status = 'unreadable'
                AND LOWER(repo_slug) = LOWER(?1)
                AND check_name = ?2",
            params![repo_slug, check_name, now],
        )?;
        Ok(())
    }

    /// Convert active waits into the ordinary worker-failed / in_review path
    /// (kill-switch off, or persistent unreadable main CI). `mark_unreadable`
    /// keeps an admit-block so new PRs are not silently deferred until a live
    /// main observation returns.
    pub fn abandon_active_main_red_waits(
        &self,
        repo_slug: Option<&str>,
        check_name: Option<&str>,
        reason: &str,
        mark_unreadable: bool,
    ) -> Result<Vec<ResolvedMainRedWake>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let waits: Vec<CiMainRedWait> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {WAIT_SELECT_COLS}
                   FROM ci_main_red_waits
                  WHERE status = 'waiting'
                    AND (?1 IS NULL OR LOWER(repo_slug) = LOWER(?1))
                    AND (?2 IS NULL OR check_name = ?2)
                  ORDER BY created_at ASC, id ASC"
            ))?;
            let rows = stmt.query_map(params![repo_slug, check_name], map_wait_row)?;
            collect_rows(rows)?
        };
        if waits.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_string();
        let new_status = if mark_unreadable { "unreadable" } else { "abandoned" };
        let mut pending = PendingEvents::new();
        let mut wakes = Vec::with_capacity(waits.len());
        for mut wait in waits {
            tx.execute(
                "UPDATE ci_main_red_waits
                    SET status = ?2,
                        resolved_at = ?3,
                        updated_at = ?3
                  WHERE id = ?1 AND status = 'waiting'",
                params![wait.id, new_status, now],
            )?;
            wait.status = new_status.to_owned();
            wait.resolved_at = Some(now.clone());
            wait.updated_at = now.clone();

            let mut product_id = String::new();
            let mut redispatched_revision_id = None;
            let mut unblocked_parent_id = None;
            let diagnostic = format!(
                "Stopped waiting for main to pass {} ({reason}). Falling back to ordinary CI-failure handling.",
                wait.check_name
            );

            if let Some(ref rev_id) = wait.revision_task_id {
                if let Some(rev) = query_task(&tx, rev_id)? {
                    product_id = rev.product_id.clone();
                    if can_resume_waiting_revision(&rev) {
                        if let Some(ref attempt_id) = wait.remediation_attempt_id {
                            let restored = tx.execute(
                                "UPDATE ci_remediations
                                    SET consumes_budget = 1
                                  WHERE id = ?1 AND consumes_budget = 0",
                                [attempt_id],
                            )?;
                            if restored > 0 {
                                tx.execute(
                                    "UPDATE tasks
                                        SET ci_attempts_used = ci_attempts_used + 1
                                      WHERE id = ?1",
                                    [&wait.parent_work_item_id],
                                )?;
                            }
                        }
                        crate::task_status_audit::execute(
                            &tx,
                            "abandon_active_main_red_waits",
                            "engine",
                            "UPDATE tasks
                                SET status = 'blocked',
                                    blocked_reason = 'worker_failed',
                                    blocked_detail = ?2,
                                    autostart = 0,
                                    last_status_actor = 'engine',
                                    updated_at = ?3
                              WHERE id = ?1",
                            params![rev.id, diagnostic, now],
                        )?;
                        redispatched_revision_id = Some(rev.id.clone());
                        stage_task_board_change(&mut pending, &tx, &rev.id)?;
                    }
                }
                if wait.parent_work_item_id != *rev_id
                    && let Some(parent) = query_task(&tx, &wait.parent_work_item_id)?
                {
                    if product_id.is_empty() {
                        product_id = parent.product_id.clone();
                    }
                    stage_task_board_change(&mut pending, &tx, &parent.id)?;
                }
            } else if let Some(parent) = query_task(&tx, &wait.parent_work_item_id)? {
                product_id = parent.product_id.clone();
                if parent.status == TaskStatus::Blocked
                    && parent.blocked_reason.as_deref() == Some(BLOCKED_REASON_WAITING_MAIN_CI)
                    && parent.deleted_at.is_none()
                    && !parent.is_parked()
                {
                    crate::task_status_audit::execute(
                        &tx,
                        "abandon_active_main_red_waits",
                        "engine",
                        "UPDATE tasks
                            SET status = 'in_review',
                                blocked_reason = NULL,
                                blocked_detail = NULL,
                                last_status_actor = 'engine',
                                updated_at = ?2
                          WHERE id = ?1",
                        params![parent.id, now],
                    )?;
                    unblocked_parent_id = Some(parent.id.clone());
                    stage_task_board_change(&mut pending, &tx, &parent.id)?;
                }
            }

            wakes.push(ResolvedMainRedWake {
                wait,
                product_id,
                redispatched_revision_id,
                unblocked_parent_id,
            });
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(wakes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use boss_protocol::{CreateChoreInput, CreateRevisionInput};

    struct OpenPrChecker;
    impl PrStateChecker for OpenPrChecker {
        fn check(&self, _pr_url: &str) -> Result<PrOpenState> {
            Ok(PrOpenState::Open)
        }
    }

    fn task_row(db: &WorkDb, id: &str) -> Task {
        query_task(&db.connect().unwrap(), id).unwrap().unwrap()
    }

    fn setup_ci_fix_revision() -> (tempfile::TempDir, WorkDb, Task, Task, String, WorkExecution) {
        let (dir, db) = open_db();
        let product = create_test_product(&db);
        let parent = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Feature PR")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/acme/widget/pull/42";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2, ci_required_state = 'fail' WHERE id = ?1",
                params![parent.id, pr_url],
            )
            .unwrap();
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id.clone(),
                work_item_id: parent.id.clone(),
                pr_url: pr_url.to_owned(),
                pr_number: 42,
                head_branch: "boss/feat".to_owned(),
                head_sha_at_trigger: "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111".to_owned(),
                attempt_kind: "fix".to_owned(),
                consumes_budget: 1,
                failed_checks: r#"[{"name":"bazel-build-test","conclusion":"FAILURE"}]"#.to_owned(),
                failure_kind: "pr_branch_ci".to_owned(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&parent.id)
                    .description("Fix bazel-build-test")
                    .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id))
                    .ci_fix(true)
                    .build(),
                &OpenPrChecker,
            )
            .unwrap();
        db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        assert_eq!(db.get_ci_attempts_used(&parent.id).unwrap(), 1);
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .repo_remote_url("https://github.com/acme/widget.git")
                    .pr_url(pr_url)
                    .build(),
            )
            .unwrap();
        (dir, db, parent, revision, attempt.id, exec)
    }

    #[test]
    fn main_red_holds_are_neutral_between_genuine_failures() {
        let (_dir, db, parent, revision, _, _) = setup_ci_fix_revision();
        let claim = MainRedClaim {
            main_commit: "abc123".into(),
            check_name: "build".into(),
        };
        for n in 0..12 {
            let item = if n % 2 == 0 { &parent.id } else { &revision.id };
            let exec = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(item)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET driver = 'kiro', started_at = created_at WHERE id = ?1",
                    [&exec.id],
                )
                .unwrap();
            db.record_main_red_wait(&exec.id, &claim, "acme/widget", "abc123", None, "main failed")
                .unwrap();
            assert!(db.active_post_start_failure_streaks().unwrap().is_empty());
        }
        for n in 0..5 {
            let item = if n % 2 == 0 { &parent.id } else { &revision.id };
            let failed = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(item)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET driver = 'kiro', started_at = created_at,
                     status = 'failed', run_done_outcome = 'blocked' WHERE id = ?1",
                    [&failed.id],
                )
                .unwrap();
            let hold = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(item)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET driver = 'kiro', started_at = created_at WHERE id = ?1",
                    [&hold.id],
                )
                .unwrap();
            db.record_main_red_wait(&hold.id, &claim, "acme/widget", "abc123", None, "main failed")
                .unwrap();
            assert_eq!(
                db.count_recent_terminal_executions(item, 0, None).unwrap(),
                (n / 2 + 1) as i64
            );
        }
        assert_eq!(
            db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
            5
        );
        db.set_post_start_streak_intentional_outcomes(false).unwrap();
        assert_eq!(
            db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
            22
        );
        db.set_post_start_streak_intentional_outcomes(true).unwrap();
        assert_eq!(
            db.active_post_start_failure_streaks().unwrap()[0].consecutive_failures,
            5
        );
    }

    #[test]
    fn record_main_red_wait_preserves_failed_attempt_refunds_budget_and_resumes_on_green() {
        let (_dir, db, parent, revision, attempt_id, exec) = setup_ci_fix_revision();
        let claim = MainRedClaim {
            main_commit: "98d12bff94ab1234567890abcdef1234567890ab".to_owned(),
            check_name: "bazel-build-test".to_owned(),
        };
        let completion = db
            .record_main_red_wait(
                &exec.id,
                &claim,
                "acme/widget",
                "98d12bff94ab1234567890abcdef1234567890ab",
                Some("https://buildkite.com/acme/widget/builds/36089"),
                "Unmodified main reproduces board-query cap failure",
            )
            .unwrap()
            .expect("completion returned");
        // Failed attempt is preserved, not suppressed/hidden.
        assert_eq!(completion.execution.status, ExecutionStatus::Failed);
        assert!(completion.attentions.is_empty());
        // Budget charge is refunded.
        assert_eq!(db.get_ci_attempts_used(&parent.id).unwrap(), 0);
        let attempt = db.get_ci_remediation(&attempt_id).unwrap().unwrap();
        assert_eq!(attempt.consumes_budget, 0);
        assert_eq!(attempt.status, "pending");
        // Revision sits in waiting_main_ci with clear wait reason.
        let rev_after = task_row(&db, &revision.id);
        assert_eq!(rev_after.status, TaskStatus::Blocked);
        assert_eq!(
            rev_after.blocked_reason.as_deref(),
            Some(BLOCKED_REASON_WAITING_MAIN_CI)
        );
        assert_eq!(rev_after.blocked_detail.as_deref(), Some("main red: bazel-build-test"));
        assert!(
            db.active_main_red_for_check("acme/widget", "bazel-build-test")
                .unwrap()
                .is_some()
        );

        // When a later main build passes the check, revision auto-redispatches.
        let wakes = db
            .resolve_main_red_waits_for_check(
                "acme/widget",
                "bazel-build-test",
                "deadbeef1234567890abcdef1234567890abcdef",
                Some("https://buildkite.com/acme/widget/builds/36100"),
            )
            .unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].redispatched_revision_id.as_deref(), Some(revision.id.as_str()));
        let rev_resumed = task_row(&db, &revision.id);
        assert_eq!(rev_resumed.status, TaskStatus::Todo);
        assert_eq!(rev_resumed.blocked_reason, None);
        assert!(rev_resumed.autostart);
        let latest_exec = db.latest_execution_for_work_item(&revision.id).unwrap().unwrap();
        assert_ne!(latest_exec.id, exec.id);
        assert_eq!(latest_exec.status, ExecutionStatus::Ready);
        assert!(!latest_exec.allow_dirty);
        assert!(
            db.active_main_red_for_check("acme/widget", "bazel-build-test")
                .unwrap()
                .is_none()
        );
        let resolved = db
            .resolved_main_red_wait_for_resume_execution(&latest_exec.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved.resolved_main_sha.as_deref(),
            Some("deadbeef1234567890abcdef1234567890abcdef")
        );
        assert!(
            db.resolved_main_red_wait_for_resume_execution(&exec.id)
                .unwrap()
                .is_none(),
            "the original failed execution must not inherit the resume notice"
        );
    }

    #[test]
    fn merged_parent_is_not_listed_as_an_active_wait() {
        let (_dir, db, parent, revision, _attempt_id, exec) = setup_ci_fix_revision();
        let claim = MainRedClaim {
            main_commit: "98d12bff94ab1234567890abcdef1234567890ab".to_owned(),
            check_name: "bazel-build-test".to_owned(),
        };
        db.record_main_red_wait(
            &exec.id,
            &claim,
            "acme/widget",
            "98d12bff94ab1234567890abcdef1234567890ab",
            None,
            "reproduces",
        )
        .unwrap();
        assert!(
            db.active_main_red_for_check("acme/widget", "bazel-build-test")
                .unwrap()
                .is_some()
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'done', blocked_reason = NULL, blocked_detail = NULL WHERE id IN (?1, ?2)",
                params![parent.id, revision.id],
            )
            .unwrap();
        assert!(
            db.active_main_red_for_check("acme/widget", "bazel-build-test")
                .unwrap()
                .is_none()
        );
        assert!(db.list_active_main_red_waits().unwrap().is_empty());
    }

    #[test]
    fn record_parent_main_red_wait_holds_and_unblocks_parent_without_spawning_revision() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let parent = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Unrelated PR")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/acme/widget/pull/99', ci_required_state = 'fail' WHERE id = ?1",
                [&parent.id],
            )
            .unwrap();
        assert!(
            db.record_parent_main_red_wait(
                &parent.id,
                "acme/widget",
                "bazel-build-test",
                "98d12bff94ab",
                Some("https://buildkite.com/acme/widget/builds/36089"),
            )
            .unwrap()
        );
        let held = task_row(&db, &parent.id);
        assert_eq!(held.status, TaskStatus::Blocked);
        assert_eq!(held.blocked_reason.as_deref(), Some(BLOCKED_REASON_WAITING_MAIN_CI));
        assert_eq!(held.blocked_detail.as_deref(), Some("main red: bazel-build-test"));
        assert_eq!(db.get_ci_attempts_used(&parent.id).unwrap(), 0);

        let wakes = db
            .resolve_main_red_waits_for_check("acme/widget", "bazel-build-test", "feedface1234", None)
            .unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].unblocked_parent_id.as_deref(), Some(parent.id.as_str()));
        let resumed = task_row(&db, &parent.id);
        assert_eq!(resumed.status, TaskStatus::InReview);
        assert_eq!(resumed.blocked_reason, None);
    }
}
