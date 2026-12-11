//! Durable CI-repair measurements, independent of `ci_remediations.status`.
//!
//! A launched fix records the original failing commit SHA (when known) and the
//! pushed repair head. The merge poller's `update_task_pr_poll_state` observes
//! the first terminal CI result on each `(family_root, head)` (first write
//! wins), retaining observations that arrive before worker completion so they
//! attach when the push is recorded. Retrigger, rebase-only, no-push,
//! infrastructure-refund, and coordinator fair-test-refund completions are
//! stored with an exclusion so green and band-aid rates omit them. Superseding
//! the remediation row does not delete the outcome. See
//! `tools/boss/docs/ci-repair-outcomes.md`.

use std::collections::HashMap;

use super::*;

pub(crate) const MIGRATION_ID: &str = "20261202_1600_ci_repair_outcomes";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ci_repair_outcomes (
            attempt_id        TEXT PRIMARY KEY,
            work_item_id      TEXT NOT NULL,
            revision_task_id  TEXT,
            attempt_kind      TEXT NOT NULL,
            exclusion         TEXT,
            original_head     TEXT,
            repair_head       TEXT,
            ci_result         TEXT,
            ci_in_flight      INTEGER NOT NULL DEFAULT 0,
            bandaid           TEXT NOT NULL,
            elapsed_ms        INTEGER,
            created_at        TEXT NOT NULL,
            updated_at        TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS ci_repair_outcomes_item_head
            ON ci_repair_outcomes (work_item_id, repair_head);
         CREATE TABLE IF NOT EXISTS ci_head_first_observations (
            work_item_id      TEXT NOT NULL,
            head_sha          TEXT NOT NULL,
            ci_result         TEXT,
            ci_in_flight      INTEGER NOT NULL DEFAULT 0,
            updated_at        TEXT NOT NULL,
            PRIMARY KEY (work_item_id, head_sha)
         );",
    )?;
    Ok(())
}

/// Why a stored attempt is omitted from countable green / band-aid rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiRepairExclusion {
    Retrigger,
    Rebase,
    NoPush,
    /// Follow-up CI on this attempt failed purely due to host infrastructure;
    /// the attempt was refunded and must not count as a failed repair.
    InfraRefund,
    /// Follow-up CI on this attempt failed with at least one unclear job; the
    /// background coordinator refunded it as an unfair test and it must not
    /// count as a failed repair.
    CoordinatorFairTestRefund,
}

impl CiRepairExclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retrigger => "retrigger",
            Self::Rebase => "rebase",
            Self::NoPush => "no_push",
            Self::InfraRefund => "infra_refund",
            Self::CoordinatorFairTestRefund => "coordinator_fair_test_refund",
        }
    }

    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            Some("retrigger") => Some(Self::Retrigger),
            Some("rebase") => Some(Self::Rebase),
            Some("no_push") => Some(Self::NoPush),
            Some("infra_refund") => Some(Self::InfraRefund),
            Some("coordinator_fair_test_refund") => Some(Self::CoordinatorFairTestRefund),
            _ => None,
        }
    }
}

/// First terminal CI result observed on the post-fix head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiRepairCiResult {
    Success,
    Fail,
}

impl CiRepairCiResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Fail => "fail",
        }
    }

    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            Some("success") => Some(Self::Success),
            Some("fail") => Some(Self::Fail),
            _ => None,
        }
    }
}

/// Suppression-only classification of the original-head → repair-head diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiRepairBandaid {
    Detected,
    NotDetected,
    Unavailable,
}

impl CiRepairBandaid {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::NotDetected => "not_detected",
            Self::Unavailable => "unavailable",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "detected" => Self::Detected,
            "not_detected" => Self::NotDetected,
            _ => Self::Unavailable,
        }
    }
}

/// One stored CI-repair observation, keyed on its family root `work_item_id`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRepairOutcome {
    pub attempt_id: String,
    pub work_item_id: String,
    pub revision_task_id: Option<String>,
    pub attempt_kind: String,
    pub exclusion: Option<CiRepairExclusion>,
    /// Original failing PR commit SHA, or `None` when the trigger carried only
    /// an episode discriminator (e.g. a Trunk queue eviction) and no launch-time
    /// PR head snapshot was captured.
    pub original_head: Option<String>,
    pub repair_head: Option<String>,
    pub ci_result: Option<CiRepairCiResult>,
    #[builder(default)]
    pub ci_in_flight: bool,
    pub bandaid: CiRepairBandaid,
    pub elapsed_ms: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

/// Measured denominators for one family root, ready to group by experiment arm.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRepairOutcomeTotals {
    /// Attempts with `exclusion IS NULL`.
    #[builder(default)]
    pub countable: u64,
    #[builder(default)]
    pub excluded_retrigger: u64,
    #[builder(default)]
    pub excluded_rebase: u64,
    /// Completions that finished without advancing the PR head.
    #[builder(default)]
    pub excluded_no_push: u64,
    /// Attempts whose follow-up CI failed only on host infrastructure and
    /// were refunded.
    #[builder(default)]
    pub excluded_infra_refund: u64,
    /// Attempts the background coordinator refunded as an unfair follow-up
    /// test, counted separately from infrastructure refunds.
    #[builder(default)]
    pub excluded_coordinator_fair_test_refund: u64,
    #[builder(default)]
    pub next_ci_green: u64,
    #[builder(default)]
    pub next_ci_red: u64,
    #[builder(default)]
    pub next_ci_unobserved: u64,
    #[builder(default)]
    pub bandaid_detected: u64,
    #[builder(default)]
    pub bandaid_not_detected: u64,
    #[builder(default)]
    pub bandaid_unavailable: u64,
    #[builder(default)]
    pub elapsed_ms: Vec<i64>,
}

impl CiRepairOutcomeTotals {
    /// Green + red. Unobserved rows are not in this denominator.
    pub fn next_ci_observed(&self) -> u64 {
        self.next_ci_green + self.next_ci_red
    }

    /// Detected + not-detected. Unavailable diffs are not in this denominator.
    pub fn bandaid_classified(&self) -> u64 {
        self.bandaid_detected + self.bandaid_not_detected
    }
}

/// Arguments for [`WorkDb::record_ci_repair_push`].
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRepairPush {
    pub attempt_id: String,
    pub work_item_id: String,
    pub revision_task_id: Option<String>,
    pub attempt_kind: String,
    pub original_head: Option<String>,
    pub repair_head: Option<String>,
    #[builder(default = CiRepairBandaid::Unavailable)]
    pub bandaid: CiRepairBandaid,
    pub execution_id: Option<String>,
}

/// Resolve the original PR commit SHA for a CI remediation attempt, keeping
/// episode identity (`trunk:...`, `mq:<sha>@<queue-sha>`) separate from commit
/// identity:
/// - `trunk:...` is a per-episode discriminator, never a commit SHA; use the
///   execution's launch-time `pr_head_before` snapshot, or `None` if absent.
/// - `mq:...` decodes via [`crate::insert_helpers::merge_queue_rebounce_pr_head`].
/// - Ordinary branch CI attempts store the raw commit SHA directly.
pub(crate) fn resolve_original_head(attempt: &CiRemediation, execution: Option<&WorkExecution>) -> Option<String> {
    let trigger = attempt.head_sha_at_trigger.trim();
    if trigger.starts_with("trunk:") {
        return execution
            .and_then(|e| e.pr_head_before.as_deref())
            .map(str::trim)
            .filter(|head| !head.is_empty())
            .map(str::to_owned);
    }
    let decoded = if trigger.starts_with("mq:") {
        crate::insert_helpers::merge_queue_rebounce_pr_head(trigger).trim()
    } else {
        trigger
    };
    (!decoded.is_empty()).then(|| decoded.to_owned())
}

fn map_outcome(row: &Row<'_>) -> rusqlite::Result<CiRepairOutcome> {
    let exclusion: Option<String> = row.get(4)?;
    let ci_result: Option<String> = row.get(7)?;
    let in_flight: i64 = row.get(8)?;
    let bandaid: String = row.get(9)?;
    Ok(CiRepairOutcome {
        attempt_id: row.get(0)?,
        work_item_id: row.get(1)?,
        revision_task_id: row.get(2)?,
        attempt_kind: row.get(3)?,
        exclusion: CiRepairExclusion::parse(exclusion.as_deref()),
        original_head: row.get(5)?,
        repair_head: row.get(6)?,
        ci_result: CiRepairCiResult::parse(ci_result.as_deref()),
        ci_in_flight: in_flight != 0,
        bandaid: CiRepairBandaid::parse(&bandaid),
        elapsed_ms: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

const OUTCOME_COLUMNS: &str = "attempt_id, work_item_id, revision_task_id, attempt_kind, exclusion,
            original_head, repair_head, ci_result, ci_in_flight, bandaid, elapsed_ms,
            created_at, updated_at";

fn read_outcome(conn: &Connection, attempt_id: &str) -> Result<Option<CiRepairOutcome>> {
    Ok(conn
        .query_row(
            &format!("SELECT {OUTCOME_COLUMNS} FROM ci_repair_outcomes WHERE attempt_id = ?1"),
            [attempt_id],
            map_outcome,
        )
        .optional()?)
}

/// Repair wall time in milliseconds: from execution start (`work_executions.started_at`,
/// which `start_execution_run` preserves across resumed sessions, falling back to the
/// earliest `work_runs.started_at`) to the completion boundary
/// (`work_executions.finished_at`). Live executions have no elapsed measurement. Never uses `work_runs.finished_at`, which `PaneSpawnRunner` stamps
/// immediately after spawning the pane.
fn elapsed_ms_for_execution(conn: &Connection, execution_id: &str, now: &str) -> Result<Option<i64>> {
    let elapsed: Option<i64> = conn
        .query_row(
            "SELECT CAST(
                 (CAST(COALESCE(we.finished_at, ?2) AS INTEGER)
                  - CAST(COALESCE(
                        we.started_at,
                        (SELECT MIN(wr.started_at)
                           FROM work_runs wr
                          WHERE wr.execution_id = we.id
                            AND wr.started_at IS NOT NULL)
                    ) AS INTEGER)) * 1000 AS INTEGER)
             FROM work_executions we
             WHERE we.id = ?1
               AND we.finished_at IS NOT NULL
               AND COALESCE(
                     we.started_at,
                     (SELECT MIN(wr.started_at)
                        FROM work_runs wr
                       WHERE wr.execution_id = we.id
                         AND wr.started_at IS NOT NULL)
                   ) IS NOT NULL",
            params![execution_id, now],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(elapsed.filter(|ms| *ms >= 0))
}

fn fill_elapsed_if_missing(conn: &Connection, attempt_id: &str, execution_id: Option<&str>, now: &str) -> Result<()> {
    let Some(execution_id) = execution_id else {
        return Ok(());
    };
    let Some(elapsed) = elapsed_ms_for_execution(conn, execution_id, now)? else {
        return Ok(());
    };
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET elapsed_ms = COALESCE(elapsed_ms, ?2)
          WHERE attempt_id = ?1",
        params![attempt_id, elapsed],
    )?;
    Ok(())
}

fn attach_early_ci_observation(
    conn: &Connection,
    attempt_id: &str,
    root: &str,
    repair_head: Option<&str>,
    now: &str,
) -> Result<()> {
    let Some(repair_head) = repair_head.map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(());
    };
    let Some((obs_result, obs_in_flight)) = conn
        .query_row(
            "SELECT ci_result, ci_in_flight
               FROM ci_head_first_observations
              WHERE work_item_id = ?1 AND head_sha = ?2",
            params![root, repair_head],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    if let Some(result) = obs_result {
        conn.execute(
            "UPDATE ci_repair_outcomes
                SET ci_result = ?2,
                    ci_in_flight = 0,
                    updated_at = ?3
              WHERE attempt_id = ?1
                AND ci_result IS NULL",
            params![attempt_id, result, now],
        )?;
    } else if obs_in_flight != 0 {
        conn.execute(
            "UPDATE ci_repair_outcomes
                SET ci_in_flight = 1,
                    updated_at = ?2
              WHERE attempt_id = ?1
                AND ci_result IS NULL",
            params![attempt_id, now],
        )?;
    }
    Ok(())
}

pub(crate) fn record_push_in_tx(conn: &Connection, push: &CiRepairPush, confirmed_push: bool) -> Result<()> {
    let now = now_string();
    let root = chain_helpers::chain_root(conn, &push.work_item_id)?;
    conn.execute(
        "INSERT OR IGNORE INTO ci_repair_outcomes (
            attempt_id, work_item_id, revision_task_id, attempt_kind, exclusion,
            original_head, repair_head, ci_result, ci_in_flight, bandaid, elapsed_ms,
            created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, NULL, 0, ?7, NULL, ?8, ?8)",
        params![
            push.attempt_id,
            root,
            push.revision_task_id,
            push.attempt_kind,
            push.original_head,
            push.repair_head,
            push.bandaid.as_str(),
            now,
        ],
    )?;
    let prior: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT exclusion, repair_head FROM ci_repair_outcomes WHERE attempt_id = ?1",
            [&push.attempt_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET ci_result = CASE WHEN ?3 IS NOT NULL AND repair_head IS NOT ?3 THEN NULL ELSE ci_result END,
                ci_in_flight = CASE WHEN ?3 IS NOT NULL AND repair_head IS NOT ?3 THEN 0 ELSE ci_in_flight END,
                exclusion = CASE WHEN exclusion IN ('no_push', 'rebase') AND ?3 IS NOT NULL AND repair_head IS NOT ?3 THEN NULL ELSE exclusion END,
                original_head = COALESCE(original_head, ?2),
                repair_head = COALESCE(?3, repair_head),
                revision_task_id = COALESCE(?4, revision_task_id),
                bandaid = CASE
                    WHEN ?3 IS NOT NULL AND repair_head IS NOT ?3 THEN ?5
                    WHEN bandaid = 'unavailable' AND ?5 != 'unavailable' THEN ?5
                    ELSE bandaid
                END,
                updated_at = ?6
          WHERE attempt_id = ?1",
        params![
            push.attempt_id,
            push.original_head,
            push.repair_head,
            push.revision_task_id,
            push.bandaid.as_str(),
            now,
        ],
    )?;
    // A confirmed push that retires the provisional `no_push` exclusion is
    // the shared boundary where every recording path restores a refunded
    // charge. The attempt-state guards inside make this idempotent.
    if confirmed_push
        && let Some((prior_exclusion, prior_repair_head)) = prior
        && prior_exclusion.as_deref() == Some(CiRepairExclusion::NoPush.as_str())
        && let Some(head) = push.repair_head.as_deref()
        && prior_repair_head.as_deref() != Some(head)
    {
        crate::ci_superseded_budget::restore_charge_in_tx(conn, &push.attempt_id, head)?;
    }
    attach_early_ci_observation(conn, &push.attempt_id, &root, push.repair_head.as_deref(), &now)?;
    fill_elapsed_if_missing(conn, &push.attempt_id, push.execution_id.as_deref(), &now)?;
    if push.execution_id.is_some() && push.repair_head.is_none() {
        prune_terminal_family(conn, &root)?;
    }
    Ok(())
}

pub(crate) fn maybe_record_push_from_completion(
    conn: &Connection,
    execution: &WorkExecution,
    task: &Task,
    pr_head_after: Option<&str>,
) -> Result<()> {
    record_push_from_execution(conn, execution, task, pr_head_after)
}

fn record_push_from_execution(
    conn: &Connection,
    execution: &WorkExecution,
    task: &Task,
    pr_head_after: Option<&str>,
) -> Result<()> {
    let repair_head = pr_head_after.map(str::trim).filter(|head| !head.is_empty());
    let Some(attempt) = crate::queue_ci_evidence::attempt_for_execution(conn, &execution.id)? else {
        return Ok(());
    };
    let is_ci_fix_revision = task.kind == TaskKind::Revision && task.created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX);
    if execution.kind != ExecutionKind::CiRemediation && !is_ci_fix_revision {
        return Ok(());
    }
    let original_head = resolve_original_head(&attempt, Some(execution));
    let no_push = repair_head.is_none()
        || original_head.as_deref() == repair_head
        || execution
            .pr_head_before
            .as_deref()
            .map(str::trim)
            .filter(|head| !head.is_empty())
            == repair_head;
    record_push_in_tx(
        conn,
        &CiRepairPush {
            attempt_id: attempt.id.clone(),
            work_item_id: attempt.work_item_id.clone(),
            revision_task_id: attempt
                .revision_task_id
                .clone()
                .or_else(|| is_ci_fix_revision.then(|| task.id.clone())),
            attempt_kind: attempt.attempt_kind.clone(),
            original_head,
            repair_head: repair_head.map(str::to_owned),
            bandaid: CiRepairBandaid::Unavailable,
            execution_id: Some(execution.id.clone()),
        },
        !no_push,
    )?;
    if no_push {
        mark_exclusion_with_head_in_tx(conn, &attempt.id, CiRepairExclusion::NoPush, &attempt, repair_head)?;
    }
    Ok(())
}

fn family_has_ci_remediation(conn: &Connection, root: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ci_remediations c
          WHERE c.work_item_id = ?1
             OR EXISTS (
                 SELECT 1 FROM tasks t
                  WHERE t.id = c.work_item_id AND t.parent_task_id = ?1
             )
             OR EXISTS (
                 SELECT 1 FROM tasks t
                  WHERE t.id = c.revision_task_id AND (t.id = ?1 OR t.parent_task_id = ?1)
             )",
        [root],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

fn prune_observations_without_remediation(conn: &Connection, root: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM ci_head_first_observations
          WHERE work_item_id = ?1 AND ((CAST(updated_at AS INTEGER) < CAST(strftime('%s', 'now') AS INTEGER) - 604800
            AND NOT EXISTS (SELECT 1 FROM work_executions e
                WHERE (e.work_item_id = ?1 OR e.work_item_id IN (SELECT id FROM tasks WHERE parent_task_id = ?1))
                  AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned'))) OR NOT EXISTS (
              SELECT 1 FROM ci_remediations c
               WHERE c.work_item_id = ci_head_first_observations.work_item_id
                  OR EXISTS (
                      SELECT 1 FROM tasks t
                       WHERE t.id = c.work_item_id
                         AND t.parent_task_id = ci_head_first_observations.work_item_id
                  )
                  OR EXISTS (
                      SELECT 1 FROM tasks t
                       WHERE t.id = c.revision_task_id
                         AND (t.id = ci_head_first_observations.work_item_id
                              OR t.parent_task_id = ci_head_first_observations.work_item_id)
                  )
          ))",
        [root],
    )?;
    Ok(())
}

fn prune_terminal_family(conn: &Connection, root: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM ci_head_first_observations WHERE work_item_id = ?1
           AND NOT EXISTS (
               SELECT 1 FROM ci_remediations c JOIN work_executions e
                 ON e.id = c.worker_id OR e.work_item_id = c.revision_task_id
               WHERE (c.work_item_id = ?1 OR c.work_item_id IN (SELECT id FROM tasks WHERE parent_task_id = ?1))
                 AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
           )",
        [root],
    )?;
    Ok(())
}

fn prune_attached_observation(conn: &Connection, root: &str, head: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM ci_head_first_observations
          WHERE work_item_id = ?1
            AND head_sha = ?2
            AND EXISTS (
                SELECT 1 FROM ci_repair_outcomes o
                 WHERE o.work_item_id = ?1
                   AND o.repair_head = ?2
                   AND o.ci_result IS NOT NULL
            )",
        params![root, head],
    )?;
    Ok(())
}

/// Terminal binding uses execution evidence only; a family poll is not push attribution.
pub(crate) fn record_terminal_execution(conn: &Connection, execution: &WorkExecution) -> Result<()> {
    let Some(task) = query_task(conn, &execution.work_item_id)? else {
        return Ok(());
    };
    let stop_head: Option<String> = conn.query_row(
        "SELECT revision_stop_contributed_head FROM work_executions WHERE id = ?1",
        [&execution.id],
        |row| row.get(0),
    )?;
    let head = execution.pr_head_after.as_deref().or(stop_head.as_deref());
    if let Some(attempt) = crate::queue_ci_evidence::attempt_for_execution(conn, &execution.id)?
        && read_outcome(conn, &attempt.id)?.is_some()
        && head.is_none()
    {
        fill_elapsed_if_missing(conn, &attempt.id, Some(&execution.id), &now_string())?;
        return Ok(());
    }
    record_push_from_execution(conn, execution, &task, head)
}

pub(crate) fn observe_ci(conn: &Connection, work_item_id: &str, head: Option<&str>, state: &str) -> Result<()> {
    let Some(head) = head.map(str::trim).filter(|head| !head.is_empty()) else {
        return Ok(());
    };
    let now = now_string();
    let root = chain_helpers::chain_root(conn, work_item_id)?;
    prune_observations_without_remediation(conn, &root)?;
    if !family_has_ci_remediation(conn, &root)? {
        return Ok(());
    }
    if state == "in_progress" || state == "pending" {
        conn.execute(
            "INSERT OR IGNORE INTO ci_head_first_observations (
                work_item_id, head_sha, ci_result, ci_in_flight, updated_at
             ) VALUES (?1, ?2, NULL, 1, ?3)",
            params![root, head, now],
        )?;
        conn.execute(
            "UPDATE ci_head_first_observations
                SET ci_in_flight = 1,
                    updated_at = ?3
              WHERE work_item_id = ?1
                AND head_sha = ?2
                AND ci_result IS NULL",
            params![root, head, now],
        )?;
        conn.execute(
            "UPDATE ci_repair_outcomes
                SET ci_in_flight = 1,
                    updated_at = ?3
              WHERE work_item_id = ?1
                AND repair_head = ?2
                AND ci_result IS NULL",
            params![root, head, now],
        )?;
        return Ok(());
    }
    if state != "success" && state != "fail" {
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO ci_head_first_observations (
            work_item_id, head_sha, ci_result, ci_in_flight, updated_at
         ) VALUES (?1, ?2, ?3, 0, ?4)",
        params![root, head, state, now],
    )?;
    conn.execute(
        "UPDATE ci_head_first_observations
            SET ci_result = ?3,
                ci_in_flight = 0,
                updated_at = ?4
          WHERE work_item_id = ?1
            AND head_sha = ?2
            AND ci_result IS NULL",
        params![root, head, state, now],
    )?;
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET ci_result = ?3,
                ci_in_flight = 0,
                updated_at = ?4
          WHERE work_item_id = ?1
            AND repair_head = ?2
            AND ci_result IS NULL",
        params![root, head, state, now],
    )?;
    prune_attached_observation(conn, &root, head)?;
    Ok(())
}

pub(crate) fn mark_exclusion_in_tx(
    conn: &Connection,
    attempt_id: &str,
    exclusion: CiRepairExclusion,
    attempt: &CiRemediation,
) -> Result<()> {
    mark_exclusion_with_head_in_tx(conn, attempt_id, exclusion, attempt, None)
}

fn mark_exclusion_with_head_in_tx(
    conn: &Connection,
    attempt_id: &str,
    exclusion: CiRepairExclusion,
    attempt: &CiRemediation,
    repair_head_override: Option<&str>,
) -> Result<()> {
    let now = now_string();
    let root = chain_helpers::chain_root(conn, &attempt.work_item_id)?;
    let original_head = resolve_original_head(attempt, None);
    let repair_head = repair_head_override
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            attempt
                .head_sha_after
                .as_deref()
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| original_head.clone());
    let repair_head = if exclusion == CiRepairExclusion::NoPush {
        repair_head_override.map(str::to_owned)
    } else {
        repair_head
    };
    conn.execute(
        "INSERT OR IGNORE INTO ci_repair_outcomes (
            attempt_id, work_item_id, revision_task_id, attempt_kind, exclusion,
            original_head, repair_head, ci_result, ci_in_flight, bandaid, elapsed_ms,
            created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 0, 'unavailable', NULL, ?8, ?8)",
        params![
            attempt_id,
            root,
            attempt.revision_task_id,
            attempt.attempt_kind,
            exclusion.as_str(),
            original_head,
            repair_head,
            now,
        ],
    )?;
    conn.execute(
        "UPDATE ci_repair_outcomes
            SET exclusion = COALESCE(exclusion, ?2),
                repair_head = COALESCE(repair_head, ?3),
                updated_at = ?4
          WHERE attempt_id = ?1",
        params![attempt_id, exclusion.as_str(), repair_head, now],
    )?;
    if exclusion == CiRepairExclusion::NoPush {
        prune_terminal_family(conn, &root)?;
    }
    Ok(())
}

fn add_to_totals(totals: &mut CiRepairOutcomeTotals, outcome: &CiRepairOutcome) {
    match outcome.exclusion {
        Some(CiRepairExclusion::Retrigger) => totals.excluded_retrigger += 1,
        Some(CiRepairExclusion::Rebase) => totals.excluded_rebase += 1,
        Some(CiRepairExclusion::NoPush) => totals.excluded_no_push += 1,
        Some(CiRepairExclusion::InfraRefund) => totals.excluded_infra_refund += 1,
        Some(CiRepairExclusion::CoordinatorFairTestRefund) => totals.excluded_coordinator_fair_test_refund += 1,
        None => {
            totals.countable += 1;
            match outcome.ci_result {
                Some(CiRepairCiResult::Success) => totals.next_ci_green += 1,
                Some(CiRepairCiResult::Fail) => totals.next_ci_red += 1,
                None => totals.next_ci_unobserved += 1,
            }
            match outcome.bandaid {
                CiRepairBandaid::Detected => totals.bandaid_detected += 1,
                CiRepairBandaid::NotDetected => totals.bandaid_not_detected += 1,
                CiRepairBandaid::Unavailable => totals.bandaid_unavailable += 1,
            }
            if let Some(elapsed) = outcome.elapsed_ms {
                totals.elapsed_ms.push(elapsed);
            }
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record that a CI-fix attempt pushed `repair_head`. Idempotent: a later
    /// call can fill a missing repair head or replace `unavailable` band-aid
    /// while `ci_result` is still unset, and does not overwrite a terminal CI.
    pub fn record_ci_repair_push(&self, push: CiRepairPush) -> Result<CiRepairOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        record_push_in_tx(&tx, &push, true)?;
        let outcome = read_outcome(&tx, &push.attempt_id)?
            .with_context(|| format!("ci_repair_outcomes row missing after push: {}", push.attempt_id))?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Record an exclusion (e.g. a pure rebase detected at completion) for an
    /// attempt independent of `ci_remediations.status` or CI outcome.
    pub fn mark_ci_repair_outcome_excluded(
        &self,
        attempt_id: &str,
        exclusion: CiRepairExclusion,
        repair_head: Option<&str>,
    ) -> Result<Option<CiRepairOutcome>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(attempt) = query_ci_remediation(&tx, attempt_id)? else {
            tx.commit()?;
            return Ok(None);
        };
        mark_exclusion_with_head_in_tx(&tx, attempt_id, exclusion, &attempt, repair_head)?;
        let outcome = read_outcome(&tx, attempt_id)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Fill band-aid classification after a compare. Does not overwrite
    /// `detected` / `not_detected` with `unavailable`.
    pub fn set_ci_repair_bandaid(&self, attempt_id: &str, bandaid: CiRepairBandaid) -> Result<Option<CiRepairOutcome>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        tx.execute(
            "UPDATE ci_repair_outcomes
                SET bandaid = CASE
                        WHEN ?2 = 'unavailable' THEN bandaid
                        ELSE ?2
                    END,
                    updated_at = ?3
              WHERE attempt_id = ?1",
            params![attempt_id, bandaid.as_str(), now],
        )?;
        let outcome = read_outcome(&tx, attempt_id)?;
        tx.commit()?;
        Ok(outcome)
    }

    pub fn ci_repair_outcome(&self, attempt_id: &str) -> Result<Option<CiRepairOutcome>> {
        let conn = self.connect()?;
        read_outcome(&conn, attempt_id)
    }

    pub fn ci_repair_outcome_for_execution(&self, execution_id: &str) -> Result<Option<CiRepairOutcome>> {
        let conn = self.connect()?;
        let Some(attempt) = crate::queue_ci_evidence::attempt_for_execution(&conn, execution_id)? else {
            return Ok(None);
        };
        read_outcome(&conn, &attempt.id)
    }

    pub fn list_ci_repair_outcomes_for_work_item(&self, work_item_id: &str) -> Result<Vec<CiRepairOutcome>> {
        let conn = self.connect()?;
        let root = chain_helpers::chain_root(&conn, work_item_id)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {OUTCOME_COLUMNS} FROM ci_repair_outcomes
              WHERE work_item_id = ?1
              ORDER BY created_at ASC, attempt_id ASC"
        ))?;
        let rows = stmt.query_map([&root], map_outcome)?;
        collect_rows(rows)
    }

    /// Measured counts keyed by family root. Roots with no rows are omitted.
    pub fn ci_repair_outcome_totals_for_roots(
        &self,
        root_ids: &[impl AsRef<str>],
    ) -> Result<HashMap<String, CiRepairOutcomeTotals>> {
        let conn = self.connect()?;
        read_totals_for_roots(&conn, root_ids)
    }
}

/// Read repair totals inside the caller's report snapshot.
pub(crate) fn read_totals_for_roots(
    conn: &Connection,
    root_ids: &[impl AsRef<str>],
) -> Result<HashMap<String, CiRepairOutcomeTotals>> {
    if root_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let root_map = chain_helpers::chain_roots(conn, root_ids)?;
    let mut normalized: Vec<String> = root_ids
        .iter()
        .map(|id| {
            root_map
                .get(id.as_ref())
                .cloned()
                .unwrap_or_else(|| id.as_ref().to_owned())
        })
        .collect();
    normalized.sort();
    normalized.dedup();
    let ids = serde_json::to_string(&normalized)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {OUTCOME_COLUMNS} FROM ci_repair_outcomes
              WHERE work_item_id IN (SELECT value FROM json_each(?1))"
    ))?;
    let rows = stmt.query_map([&ids], map_outcome)?;
    let mut totals: HashMap<String, CiRepairOutcomeTotals> = HashMap::new();
    for row in rows {
        let outcome = row?;
        add_to_totals(totals.entry(outcome.work_item_id.clone()).or_default(), &outcome);
    }
    Ok(totals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use boss_protocol::{CreateExecutionInput, CreateRevisionInput, ExecutionKind, ExecutionStatus};

    const PR: &str = "https://github.com/foo/bar/pull/9";

    fn fixture(db: &WorkDb) -> (String, String, CiRemediation) {
        let product = create_test_product_with_repo(db, "Repair", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(db, product.id.clone(), "fix-ci");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id,
                work_item_id: chore.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        (chore.id, attempt.id.clone(), attempt)
    }

    fn poll(db: &WorkDb, item: &str, head: &str, state: &str) {
        db.update_task_pr_poll_state(
            item,
            PrPollStateInput {
                pr_head_sha: Some(head),
                ci_required_state: state,
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn push(db: &WorkDb, attempt: &CiRemediation, repair_head: &str, execution_id: Option<&str>) -> CiRepairOutcome {
        db.record_ci_repair_push(
            CiRepairPush::builder()
                .attempt_id(attempt.id.clone())
                .work_item_id(attempt.work_item_id.clone())
                .maybe_revision_task_id(attempt.revision_task_id.clone())
                .attempt_kind(attempt.attempt_kind.clone())
                .maybe_original_head(resolve_original_head(attempt, None))
                .repair_head(repair_head.to_owned())
                .maybe_execution_id(execution_id.map(str::to_owned))
                .build(),
        )
        .unwrap()
    }

    fn live_ci_execution(db: &WorkDb, work_item_id: &str) -> (WorkExecution, WorkRun) {
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .kind(ExecutionKind::CiRemediation)
                    .status(ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:foo/bar.git")
                    .build(),
            )
            .unwrap();
        let (exec, run) = db
            .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/workspaces/ws-1")
            .unwrap();
        finish_run_worker_pane_alive(db, &exec.id, &run.id, Some("Spawned worker pane in slot 1."));
        (exec, run)
    }

    #[test]
    fn push_in_flight_then_green_is_first_write_wins() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        poll(&db, &chore, "repair", "in_progress");
        let mid = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert!(mid.ci_in_flight);
        assert_eq!(mid.ci_result, None);
        poll(&db, &chore, "repair", "success");
        poll(&db, &chore, "repair", "fail");
        let done = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(done.ci_result, Some(CiRepairCiResult::Success));
        assert!(!done.ci_in_flight);
        assert_eq!(done.original_head.as_deref(), Some("orig"));
        assert_eq!(done.repair_head.as_deref(), Some("repair"));
    }

    #[test]
    fn push_in_flight_then_red_is_first_write_wins() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        poll(&db, &chore, "repair", "in_progress");
        poll(&db, &chore, "repair", "fail");
        poll(&db, &chore, "repair", "success");
        let done = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(done.ci_result, Some(CiRepairCiResult::Fail));
    }

    #[test]
    fn terminal_ci_observed_before_completion_is_retained_first_write_wins() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let (exec, _) = live_ci_execution(&db, &chore);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();

        // Worker pushes `repair`; poller sees it fail, then CI reruns and turns
        // green — all before the worker calls completion.
        poll(&db, &chore, "repair", "fail");
        poll(&db, &chore, "repair", "success");

        db.record_worker_pr_completion(
            &exec.id,
            PR,
            Some("repair"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();

        let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Fail));
        assert!(!outcome.ci_in_flight);
    }

    #[test]
    fn completion_after_final_merge_poll_attaches_prior_green_observation() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let (exec, _) = live_ci_execution(&db, &chore);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();

        poll(&db, &chore, "repair", "in_progress");
        poll(&db, &chore, "repair", "success");

        // PR merges before worker completes; no further open-PR polls happen.
        db.record_worker_pr_completion(&exec.id, PR, Some("repair"), None, WorkerPrCompletionTarget::Done, None)
            .unwrap()
            .unwrap();

        let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Success));
        assert!(!outcome.ci_in_flight);
    }

    #[test]
    fn completion_without_push_records_no_push_exclusion() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let (exec, _) = live_ci_execution(&db, &chore);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();

        // Worker completes without advancing past `orig`.
        db.record_worker_pr_completion(
            &exec.id,
            PR,
            Some("orig"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();

        let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
        assert_eq!(outcome.repair_head.as_deref(), Some("orig"));
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.countable, 0);
        assert_eq!(row.excluded_no_push, 1);
    }

    #[test]
    fn observations_are_not_recorded_without_a_remediation() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "NoRemediation", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(&db, product.id, "plain");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        poll(&db, &chore.id, "some-head", "success");
        let count: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM ci_head_first_observations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        assert!(db.ci_repair_outcome_totals_for_roots(&[&chore.id]).unwrap().is_empty());
    }

    #[test]
    fn namespaced_mq_and_trunk_attempts_resolve_real_original_head_or_none() {
        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "QueueRepair", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "fix-queue-ci");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();

        // 1) GitHub merge-queue rebounce key `mq:<sha>@<queue-sha>` decodes to `<sha>`.
        let mq = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "mq:abc1234@queue999".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: Some("queue999".into()),
            })
            .unwrap()
            .unwrap();
        let (mq_exec, _) = live_ci_execution(&db, &chore.id);
        db.mark_ci_remediation_running(&mq.id, "lease-mq", "ws-mq", &mq_exec.id)
            .unwrap();
        db.record_worker_pr_completion(
            &mq_exec.id,
            PR,
            Some("def5678"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();
        let mq_out = db.ci_repair_outcome(&mq.id).unwrap().unwrap();
        assert_eq!(mq_out.original_head.as_deref(), Some("abc1234"));
        assert_eq!(mq_out.repair_head.as_deref(), Some("def5678"));

        // 2) Trunk eviction with launch-time `pr_head_before` captures the real PR head.
        let trunk_known = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "trunk:entry_1@2026-07-23T01:32:50.000Z".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "trunk_queue_eviction".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let (trunk_exec, _) = live_ci_execution(&db, &chore.id);
        db.set_execution_pr_head_before(&trunk_exec.id, "def5678").unwrap();
        db.mark_ci_remediation_running(&trunk_known.id, "lease-t1", "ws-t1", &trunk_exec.id)
            .unwrap();
        db.record_worker_pr_completion(
            &trunk_exec.id,
            PR,
            Some("ghi9012"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();
        let trunk_known_out = db.ci_repair_outcome(&trunk_known.id).unwrap().unwrap();
        assert_eq!(trunk_known_out.original_head.as_deref(), Some("def5678"));
        assert_eq!(trunk_known_out.repair_head.as_deref(), Some("ghi9012"));

        // 3) Trunk eviction without `pr_head_before` stores `original_head = None` explicitly.
        let trunk_unknown = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id,
                work_item_id: chore.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "trunk:entry_2@2026-07-23T02:00:00.000Z".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "trunk_queue_eviction".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let (trunk_exec2, _) = live_ci_execution(&db, &chore.id);
        db.mark_ci_remediation_running(&trunk_unknown.id, "lease-t2", "ws-t2", &trunk_exec2.id)
            .unwrap();
        db.record_worker_pr_completion(
            &trunk_exec2.id,
            PR,
            Some("jkl3456"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();
        let trunk_unknown_out = db.ci_repair_outcome(&trunk_unknown.id).unwrap().unwrap();
        assert_eq!(trunk_unknown_out.original_head, None);
        assert_eq!(trunk_unknown_out.repair_head.as_deref(), Some("jkl3456"));
    }

    #[test]
    fn retrigger_and_rebase_are_excluded_from_countable_rates() {
        let (_dir, db) = open_db();
        let (chore, _, fix) = fixture(&db);
        push(&db, &fix, "repair", None);
        poll(&db, &chore, "repair", "success");

        let retrigger = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: fix.product_id.clone(),
                work_item_id: chore.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig2".into(),
                attempt_kind: "retrigger".into(),
                consumes_budget: 0,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.mark_ci_remediation_retriggered(&retrigger.id).unwrap();
        // A later head snapshot cannot turn an explicit retrigger into a code repair.
        push(&db, &retrigger, "later-head", None);
        let rebase = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: fix.product_id.clone(),
                work_item_id: chore.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig3".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.mark_ci_remediation_succeeded_via_rebase(&rebase.id, Some("rebased"))
            .unwrap();

        let retrigger_row = db.ci_repair_outcome(&retrigger.id).unwrap().unwrap();
        assert_eq!(retrigger_row.exclusion, Some(CiRepairExclusion::Retrigger));
        let rebase_row = db.ci_repair_outcome(&rebase.id).unwrap().unwrap();
        assert_eq!(rebase_row.exclusion, Some(CiRepairExclusion::Rebase));

        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.countable, 1);
        assert_eq!(row.excluded_retrigger, 1);
        assert_eq!(row.excluded_rebase, 1);
        assert_eq!(row.next_ci_green, 1);
        assert_eq!(row.next_ci_observed(), 1);
        assert_eq!(row.next_ci_unobserved, 0);
    }

    #[test]
    fn infra_refund_excludes_attempt_from_countable_rates() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        poll(&db, &chore, "repair", "fail");
        db.mark_ci_remediation_abandoned_with_head(&attempt.id, "new_head_sha_inflight", Some("repair"))
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET ci_attempts_used = 1 WHERE id = ?1", [&chore])
                .unwrap();
        }
        let refunded = db
            .refund_ci_attempt_for_infra_failure(&chore, "repair")
            .unwrap()
            .expect("refunded attempt id");
        assert_eq!(refunded, attempt.id);
        let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(outcome.exclusion, Some(CiRepairExclusion::InfraRefund));
        assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Fail));
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.countable, 0);
        assert_eq!(row.excluded_infra_refund, 1);
        assert_eq!(row.next_ci_red, 0);
        assert_eq!(row.excluded_coordinator_fair_test_refund, 0);
    }

    #[test]
    fn coordinator_fair_test_refund_serializes_parses_and_aggregates_separately() {
        assert_eq!(
            CiRepairExclusion::CoordinatorFairTestRefund.as_str(),
            "coordinator_fair_test_refund"
        );
        assert_eq!(
            CiRepairExclusion::parse(Some("coordinator_fair_test_refund")),
            Some(CiRepairExclusion::CoordinatorFairTestRefund)
        );
        assert_eq!(
            CiRepairExclusion::parse(Some("infra_refund")),
            Some(CiRepairExclusion::InfraRefund)
        );

        let (_dir, db) = open_db();
        let product = create_test_product_with_repo(&db, "Repair", Some("git@github.com:foo/bar.git"));
        let chore = create_test_chore_manual(&db, product.id.clone(), "fix-ci");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let coordinator = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig-coord".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let infra = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: product.id,
                work_item_id: chore.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig-infra".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        push(&db, &coordinator, "repair-coord", None);
        push(&db, &infra, "repair-infra", None);
        poll(&db, &chore.id, "repair-coord", "fail");
        poll(&db, &chore.id, "repair-infra", "fail");

        db.mark_ci_repair_outcome_excluded(
            &coordinator.id,
            CiRepairExclusion::CoordinatorFairTestRefund,
            Some("repair-coord"),
        )
        .unwrap()
        .expect("coordinator exclusion row");
        db.mark_ci_repair_outcome_excluded(&infra.id, CiRepairExclusion::InfraRefund, Some("repair-infra"))
            .unwrap()
            .expect("infra exclusion row");

        let coordinator_row = db.ci_repair_outcome(&coordinator.id).unwrap().unwrap();
        assert_eq!(
            coordinator_row.exclusion,
            Some(CiRepairExclusion::CoordinatorFairTestRefund)
        );
        let stored: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT exclusion FROM ci_repair_outcomes WHERE attempt_id = ?1",
                [&coordinator.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "coordinator_fair_test_refund");

        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore.id]).unwrap();
        let row = totals.get(&chore.id).unwrap();
        assert_eq!(row.countable, 0);
        assert_eq!(row.excluded_coordinator_fair_test_refund, 1);
        assert_eq!(row.excluded_infra_refund, 1);
        assert_eq!(row.next_ci_red, 0);
    }

    #[test]
    fn superseded_attempt_retains_its_outcome() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        poll(&db, &chore, "repair", "fail");
        db.abandon_active_ci_remediations_for_work_item(&chore, "superseded_by_resolved_ci", true)
            .unwrap();
        let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Fail));
        assert_eq!(outcome.repair_head.as_deref(), Some("repair"));
        let listed = db.list_ci_repair_outcomes_for_work_item(&chore).unwrap();
        assert_eq!(listed.len(), 1);
    }

    #[test]
    fn bandaid_detected_not_detected_and_unavailable() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let row = push(&db, &attempt, "repair", None);
        assert_eq!(row.bandaid, CiRepairBandaid::Unavailable);
        db.set_ci_repair_bandaid(&attempt.id, CiRepairBandaid::Detected)
            .unwrap();
        db.set_ci_repair_bandaid(&attempt.id, CiRepairBandaid::Unavailable)
            .unwrap();
        assert_eq!(
            db.ci_repair_outcome(&attempt.id).unwrap().unwrap().bandaid,
            CiRepairBandaid::Detected
        );

        let second = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: attempt.product_id.clone(),
                work_item_id: chore.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig-b".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.record_ci_repair_push(
            CiRepairPush::builder()
                .attempt_id(second.id.clone())
                .work_item_id(chore.clone())
                .attempt_kind("fix")
                .original_head("orig-b")
                .repair_head("repair-b")
                .bandaid(CiRepairBandaid::NotDetected)
                .build(),
        )
        .unwrap();
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.bandaid_detected, 1);
        assert_eq!(row.bandaid_not_detected, 1);
        assert_eq!(row.bandaid_classified(), 2);
        assert_eq!(row.bandaid_unavailable, 0);
    }

    #[test]
    fn elapsed_ms_measures_to_execution_completion_not_pane_spawn_or_agent_active_ms() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let (exec, run1) = live_ci_execution(&db, &chore);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();

        // Simulate a real PaneSpawnRunner lifecycle: run1 started at T=now-120s
        // and finished 2 seconds later at pane spawn; a resumed run2 started at
        // T=now-60s and finished 2 seconds later at pane spawn; agent_active_ms
        // is 250ms; execution completes now (~120s after initial start).
        let now_s: i64 = now_string().parse().unwrap();
        let initial_start = now_s - 120;
        let spawn_done = initial_start + 2;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET started_at = ?2 WHERE id = ?1",
                params![&exec.id, initial_start.to_string()],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs
                    SET started_at = ?2, finished_at = ?3, agent_active_ms = 250
                  WHERE id = ?1",
                params![&run1.id, initial_start.to_string(), spawn_done.to_string()],
            )
            .unwrap();

        // Resumed session transitions execution back to ready and creates a
        // second work_runs row with a later started_at, while
        // work_executions.started_at stays at initial_start.
        db.connect()
            .unwrap()
            .execute("UPDATE work_executions SET status = 'ready' WHERE id = ?1", [&exec.id])
            .unwrap();
        let (_, run2) = db
            .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/workspaces/ws-1")
            .unwrap();
        finish_run_worker_pane_alive(&db, &exec.id, &run2.id, Some("Resumed worker pane."));
        let resume_start = now_s - 60;
        let resume_spawn_done = resume_start + 2;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs
                    SET started_at = ?2, finished_at = ?3, agent_active_ms = 500
                  WHERE id = ?1",
                params![&run2.id, resume_start.to_string(), resume_spawn_done.to_string()],
            )
            .unwrap();

        db.record_worker_pr_completion(
            &exec.id,
            PR,
            Some("repair"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();

        let row = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        let elapsed = row.elapsed_ms.expect("elapsed_ms should be recorded at completion");
        // Must reflect ~120s wall time to completion, NOT 2s spawn latency and NOT 250/500ms active time.
        assert!(
            (115_000..=130_000).contains(&elapsed),
            "expected ~120_000ms wall time from initial start to completion, got {elapsed}"
        );
        assert_ne!(elapsed, 2_000);
        assert_ne!(elapsed, 250);
        assert_ne!(elapsed, 500);
    }

    #[test]
    fn record_worker_pr_completion_writes_the_push_and_poll_observes_it() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let (exec, _) = live_ci_execution(&db, &chore);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();
        db.record_worker_pr_completion(
            &exec.id,
            PR,
            Some("repair"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .unwrap();
        let row = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(row.original_head.as_deref(), Some("orig"));
        assert_eq!(row.repair_head.as_deref(), Some("repair"));
        assert_eq!(row.bandaid, CiRepairBandaid::Unavailable);
        poll(&db, &chore, "repair", "in_progress");
        poll(&db, &chore, "repair", "success");
        let done = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(done.ci_result, Some(CiRepairCiResult::Success));
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let agg = totals.get(&chore).unwrap();
        assert_eq!(agg.countable, 1);
        assert_eq!(agg.next_ci_green, 1);
        assert_eq!(agg.next_ci_unobserved, 0);
        assert_eq!(agg.bandaid_unavailable, 1);
    }

    #[test]
    fn raw_pr_head_ci_state_overrides_synthetic_queue_fail_for_observation() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        db.update_task_pr_poll_state_with_raw_ci(
            &chore,
            PrPollStateInput {
                pr_head_sha: Some("repair"),
                ci_required_state: "fail",
                ..Default::default()
            },
            Some("success"),
        )
        .unwrap();
        let done = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(done.ci_result, Some(CiRepairCiResult::Success));
    }

    #[test]
    fn revision_chain_outcomes_and_observations_normalize_to_family_root() {
        let (_dir, db) = open_db();
        let (root, _, _) = fixture(&db);
        let rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root)
                    .name("ci-fix-rev")
                    .description("fix failing CI")
                    .created_via("ci-fix:attempt-1")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let product_id = db.get_work_item(&root).unwrap().product_id().to_owned();
        let rev_attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id,
                work_item_id: rev.id.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "orig-rev".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();

        // Push recorded with non-root revision id; poll observed on root id.
        push(&db, &rev_attempt, "repair-rev", None);
        poll(&db, &root, "repair-rev", "success");

        let outcome = db.ci_repair_outcome(&rev_attempt.id).unwrap().unwrap();
        assert_eq!(outcome.work_item_id, root);
        assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Success));

        let by_root = db.list_ci_repair_outcomes_for_work_item(&root).unwrap();
        let by_rev = db.list_ci_repair_outcomes_for_work_item(&rev.id).unwrap();
        assert_eq!(by_root.len(), 1);
        assert_eq!(by_rev, by_root);

        let totals = db.ci_repair_outcome_totals_for_roots(&[&root]).unwrap();
        let agg = totals.get(&root).unwrap();
        assert_eq!(agg.countable, 1);
        assert_eq!(agg.next_ci_green, 1);
    }

    #[test]
    fn unobserved_countable_attempts_are_a_measured_denominator() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        push(&db, &attempt, "repair", None);
        let totals = db.ci_repair_outcome_totals_for_roots(&[&chore]).unwrap();
        let row = totals.get(&chore).unwrap();
        assert_eq!(row.countable, 1);
        assert_eq!(row.next_ci_unobserved, 1);
        assert_eq!(row.next_ci_observed(), 0);
    }

    #[test]
    fn cancel_after_green_observation_keeps_attempt_and_first_result() {
        let (_dir, db) = open_db();
        let (chore, _, attempt) = fixture(&db);
        let (exec, _) = live_ci_execution(&db, &chore);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();

        poll(&db, &chore, "repair", "success");
        assert!(db.ci_repair_outcome(&attempt.id).unwrap().is_none());
        db.set_revision_stop_contributed_head(&exec.id, "repair").unwrap();

        db.cancel_execution(&exec.id).unwrap();
        let after_cancel = db
            .record_worker_pr_completion(
                &exec.id,
                PR,
                Some("repair"),
                None,
                WorkerPrCompletionTarget::InReview,
                None,
            )
            .unwrap();
        assert!(after_cancel.is_none());

        let kept = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(kept.repair_head.as_deref(), Some("repair"));
        assert_eq!(kept.ci_result, Some(CiRepairCiResult::Success));
    }
    #[test]
    fn provisional_polls_do_not_assign_foreign_or_intermediate_heads_or_elapsed() {
        let (_dir, db) = open_db();
        let (root, _, attempt) = fixture(&db);
        let (exec, _) = live_ci_execution(&db, &root);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET started_at = ?2 WHERE id = ?1",
                params![exec.id, (now_string().parse::<i64>().unwrap() - 120).to_string()],
            )
            .unwrap();
        poll(&db, &root, "human", "success");
        poll(&db, &root, "partial", "fail");
        assert!(db.ci_repair_outcome(&attempt.id).unwrap().is_none());
        poll(&db, &root, "final", "success");
        db.record_worker_pr_completion(
            &exec.id,
            PR,
            Some("final"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap();
        let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
        assert_eq!(outcome.repair_head.as_deref(), Some("final"));
        assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Success));
        assert!(outcome.elapsed_ms.unwrap() >= 120_000);
    }

    #[test]
    fn canonical_no_op_and_blocked_paths_retain_no_push_attempts() {
        for blocked in [false, true] {
            let (_dir, db) = open_db();
            let (root, _, attempt) = fixture(&db);
            let (exec, _) = live_ci_execution(&db, &root);
            db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
                .unwrap();
            if blocked {
                db.record_worker_failure(&exec.id, "credential unavailable").unwrap();
            } else {
                db.record_worker_no_op_completion(&exec.id, "no change needed", None)
                    .unwrap();
            }
            let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
            assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
            assert_eq!(outcome.repair_head, None);
            let totals = db.ci_repair_outcome_totals_for_roots(&[&root]).unwrap();
            assert_eq!(totals[&root].excluded_no_push, 1);
            assert_eq!(totals[&root].countable, 0);
        }
    }

    #[test]
    fn cancel_without_push_never_borrows_family_heads() {
        for observation in [None, Some("orig")] {
            let (_dir, db) = open_db();
            let (root, _, attempt) = fixture(&db);
            let (exec, _) = live_ci_execution(&db, &root);
            db.set_execution_pr_head_before(&exec.id, "previous-repair").unwrap();
            db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
                .unwrap();
            if let Some(head) = observation {
                poll(&db, &root, head, "fail");
            }
            db.cancel_execution(&exec.id).unwrap();
            let outcome = db.ci_repair_outcome(&attempt.id).unwrap().unwrap();
            assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
            assert_eq!(outcome.repair_head, None);
            assert_eq!(outcome.ci_result, None);
        }
    }
    #[test]
    fn later_attempt_cancel_does_not_reuse_the_previous_attempts_observations() {
        let (_dir, db) = open_db();
        let (root, _, first) = fixture(&db);
        push(&db, &first, "previous-repair", None);
        poll(&db, &root, "previous-repair", "fail");
        let second = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: first.product_id,
                work_item_id: root.clone(),
                pr_url: PR.into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: "previous-repair".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let (exec, _) = live_ci_execution(&db, &root);
        db.set_execution_pr_head_before(&exec.id, "previous-repair").unwrap();
        db.mark_ci_remediation_running(&second.id, "lease-1", "ws-1", &exec.id)
            .unwrap();
        poll(&db, &root, "orig", "fail");
        db.cancel_execution(&exec.id).unwrap();
        let outcome = db.ci_repair_outcome(&second.id).unwrap().unwrap();
        assert_eq!(outcome.repair_head, None);
        assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
        assert_eq!(
            db.ci_repair_outcome(&first.id).unwrap().unwrap().repair_head.as_deref(),
            Some("previous-repair")
        );
    }

    #[test]
    fn terminal_cleanup_is_scoped_and_preserves_other_live_families() {
        let (_dir, db) = open_db();
        let (root, _, attempt) = fixture(&db);
        let (exec, _) = live_ci_execution(&db, &root);
        db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
            .unwrap();
        poll(&db, &root, "unattributed", "fail");
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO ci_head_first_observations VALUES ('other-family', 'head', 'success', 0, '0')",
            [],
        )
        .unwrap();
        drop(conn);
        db.cancel_execution(&exec.id).unwrap();
        let conn = db.connect().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ci_head_first_observations WHERE work_item_id = ?1",
                [&root],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        let other: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ci_head_first_observations WHERE work_item_id = 'other-family'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(other, 1);
    }
}
