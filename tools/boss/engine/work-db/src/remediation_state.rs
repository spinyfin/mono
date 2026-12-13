use std::collections::HashMap;

use super::*;

/// `(exhausted, failing)` predicates over uncleared CI signals, shared by the
/// per-PR card state and the open-PR snapshot so the two cannot drift.
const CI_SIGNAL_EXISTS_COLUMNS: &str = "\
EXISTS(SELECT 1 FROM task_blocked_signals s WHERE s.work_item_id = t.id
       AND s.reason = 'ci_failure_exhausted' AND s.cleared_at IS NULL),
EXISTS(SELECT 1 FROM task_blocked_signals s WHERE s.work_item_id = t.id
       AND s.reason = 'ci_failure' AND s.cleared_at IS NULL)";

fn ci_card_state_label(exhausted: bool, failing: bool) -> &'static str {
    if exhausted {
        "exhausted"
    } else if failing {
        "in_flight"
    } else {
        "clear"
    }
}

pub(crate) const CONFLICT_AGENT_REVISION_FAILED_PREFIX: &str = "agent_revision_failed:";

pub(crate) fn is_retryable_failed_conflict_reason(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| r.starts_with(CONFLICT_AGENT_REVISION_FAILED_PREFIX))
}

pub(crate) fn is_retryable_failed_conflict_attempt(attempt: &ConflictResolution) -> bool {
    attempt.status == "failed" && is_retryable_failed_conflict_reason(attempt.failure_reason.as_deref())
}

pub(crate) fn pushed_head_for_revision_attempt(
    conn: &Connection,
    table: &str,
    attempt_id: &str,
) -> Result<Option<String>> {
    debug_assert!(matches!(table, "ci_remediations" | "conflict_resolutions"));
    let trigger_col = if table == "ci_remediations" {
        "head_sha_at_trigger"
    } else {
        "head_sha_before"
    };
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            &format!("SELECT revision_task_id, head_sha_after, {trigger_col} FROM {table} WHERE id = ?1"),
            [attempt_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((Some(revision), after, trigger_raw)) = row else {
        return Ok(None);
    };
    if let Some(existing) = after.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
        return Ok(Some(existing));
    }
    let trigger_head = trigger_raw.as_deref().map(|raw| {
        if table == "ci_remediations" {
            crate::merge_queue_rebounce_pr_head(raw).trim()
        } else {
            raw.trim()
        }
    });
    let candidate: Option<String> = conn
        .query_row(
            "SELECT COALESCE(
                        CASE
                            WHEN NULLIF(TRIM(pr_head_after), '') IS NOT NULL
                             AND (NULLIF(TRIM(pr_head_before), '') IS NULL
                                  OR TRIM(pr_head_after) != TRIM(pr_head_before))
                            THEN TRIM(pr_head_after)
                        END,
                        CASE
                            WHEN NULLIF(TRIM(revision_stop_contributed_head), '') IS NOT NULL
                             AND TRIM(revision_stop_contributed_head) != COALESCE(TRIM(pr_head_before), '')
                            THEN TRIM(revision_stop_contributed_head)
                        END
                    ) AS pushed
               FROM work_executions
              WHERE work_item_id = ?1
                AND ((NULLIF(TRIM(pr_head_after), '') IS NOT NULL
                      AND (NULLIF(TRIM(pr_head_before), '') IS NULL
                           OR TRIM(pr_head_after) != TRIM(pr_head_before)))
                     OR (NULLIF(TRIM(revision_stop_contributed_head), '') IS NOT NULL
                         AND TRIM(revision_stop_contributed_head) != COALESCE(TRIM(pr_head_before), '')))
              ORDER BY (NULLIF(TRIM(pr_head_after), '') IS NOT NULL
                        AND (NULLIF(TRIM(pr_head_before), '') IS NULL
                             OR TRIM(pr_head_after) != TRIM(pr_head_before))) DESC,
                       finished_at IS NULL,
                       CAST(finished_at AS INTEGER) DESC,
                       id DESC
              LIMIT 1",
            [&revision],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(candidate.filter(|pushed| match trigger_head {
        Some(t) if !t.is_empty() && !t.starts_with("trunk:") => pushed.as_str() != t,
        _ => true,
    }))
}

pub(crate) fn agent_conflict_revision_failed_without_head(
    conn: &Connection,
    attempt_id: &str,
    revision_task_id: &str,
) -> Result<bool> {
    if pushed_head_for_revision_attempt(conn, "conflict_resolutions", attempt_id)?.is_some() {
        return Ok(false);
    }
    let Some(rev) = query_task(conn, revision_task_id)? else {
        return Ok(false);
    };
    if rev.status == TaskStatus::InReview {
        return Ok(false);
    }
    if crate::conflict_res::is_conflict_revision_running_or_queued_on(conn, revision_task_id)? {
        return Ok(false);
    }
    let has_failed_execution: bool = conn.query_row(
        "SELECT EXISTS (
                    SELECT 1 FROM work_executions
                     WHERE work_item_id = ?1
                       AND (status = 'failed' OR pre_start_failure_count > 0)
                )
                AND NOT EXISTS (
                    SELECT 1 FROM work_executions
                     WHERE work_item_id = ?1
                       AND status = 'completed'
                )",
        [revision_task_id],
        |row| row.get(0),
    )?;
    if has_failed_execution {
        return Ok(true);
    }
    let non_supersede_archived_or_failed_dispatch: bool = conn.query_row(
        "SELECT (status = 'archived'
                 AND COALESCE(archived_by, '') NOT IN (?2, ?3, 'progression_superseded_revision', ?4))
             OR (deleted_at IS NOT NULL AND status != 'archived')
             OR dispatch_failed_error IS NOT NULL
           FROM tasks
          WHERE id = ?1",
        params![
            revision_task_id,
            crate::ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION,
            crate::ARCHIVE_MECHANISM_CI_WATCH_SUPERSESSION,
            crate::conflict_mismatch::ARCHIVE_MECHANISM_CONFLICT_REWRITE_ANSWER,
        ],
        |row| row.get(0),
    )?;
    Ok(non_supersede_archived_or_failed_dispatch)
}

pub(crate) fn finalize_remediation_attempts_for_revision_end_in_tx(
    conn: &Connection,
    revision_task_id: &str,
    reason: &str,
    pr_merged: bool,
) -> Result<()> {
    let now = now_string();
    let ci_ids: Vec<String> = conn
        .prepare(
            "SELECT id FROM ci_remediations
              WHERE revision_task_id = ?1
                AND status IN ('pending', 'running')",
        )?
        .query_map([revision_task_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for attempt_id in ci_ids {
        let pushed = pushed_head_for_revision_attempt(conn, "ci_remediations", &attempt_id)?;
        if pr_merged {
            if pushed.is_some() {
                crate::blocking::mark_ci_remediation_succeeded_in_tx(conn, &attempt_id, pushed.as_deref())?;
            } else {
                conn.execute(
                    "UPDATE ci_remediations
                        SET status         = 'abandoned',
                            failure_reason = 'pr_merged',
                            finished_at    = COALESCE(finished_at, ?2)
                      WHERE id = ?1
                        AND status IN ('pending', 'running')",
                    params![attempt_id, now],
                )?;
                crate::ci_superseded_budget::refund_in_tx(conn, &attempt_id)?;
            }
        } else {
            let ci_reason = if pushed.is_some() && reason == "revision_completed_without_push" {
                "revision_completed_without_green_ci"
            } else {
                reason
            };
            conn.execute(
                "UPDATE ci_remediations
                    SET status         = 'failed',
                        failure_reason = ?2,
                        head_sha_after = COALESCE(?3, head_sha_after),
                        finished_at    = COALESCE(finished_at, ?4)
                  WHERE id = ?1
                    AND status IN ('pending', 'running')",
                params![attempt_id, ci_reason, pushed.as_deref(), now],
            )?;
        }
    }

    if !pr_merged
        && reason == "execution_failed"
        && crate::conflict_stop::has_declared_blocker_for_revision_on(conn, revision_task_id)?
    {
        return Ok(());
    }
    let conflict_ids: Vec<String> = conn
        .prepare(
            "SELECT id FROM conflict_resolutions
              WHERE revision_task_id = ?1
                AND status IN ('pending', 'running')",
        )?
        .query_map([revision_task_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for attempt_id in conflict_ids {
        let pushed = pushed_head_for_revision_attempt(conn, "conflict_resolutions", &attempt_id)?;
        if pr_merged {
            if pushed.is_some() {
                crate::conflict_res::mark_conflict_resolution_succeeded_at_rung_in_tx(
                    conn,
                    &attempt_id,
                    pushed.as_deref(),
                    crate::conflict_res::RUNG_FULL_WORKER,
                )?;
            } else {
                conn.execute(
                    "UPDATE conflict_resolutions
                        SET status         = 'abandoned',
                            failure_reason = 'pr_merged',
                            finished_at    = COALESCE(finished_at, ?2)
                      WHERE id = ?1
                        AND status IN ('pending', 'running')",
                    params![attempt_id, now],
                )?;
            }
        } else {
            let conflict_reason = if reason.starts_with(CONFLICT_AGENT_REVISION_FAILED_PREFIX) {
                reason.to_owned()
            } else {
                format!("{CONFLICT_AGENT_REVISION_FAILED_PREFIX}{reason}")
            };
            conn.execute(
                "UPDATE conflict_resolutions
                    SET status            = 'failed',
                        failure_reason    = ?2,
                        head_sha_after    = COALESCE(?3, head_sha_after),
                        observed_base_sha = COALESCE(observed_base_sha, base_sha_at_trigger),
                        resolved_by_rung  = NULL,
                        finished_at       = COALESCE(finished_at, ?4)
                  WHERE id = ?1
                    AND status IN ('pending', 'running')",
                params![attempt_id, conflict_reason, pushed.as_deref(), now],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn finalize_remediation_attempts_if_revision_dead_in_tx(
    conn: &Connection,
    work_item_id: &str,
    reason: &str,
) -> Result<()> {
    let Some(task) = query_task(conn, work_item_id)? else {
        return Ok(());
    };
    if task.kind != TaskKind::Revision {
        return Ok(());
    }
    if crate::conflict_res::is_conflict_revision_running_or_queued_on(conn, work_item_id)? {
        return Ok(());
    }
    finalize_remediation_attempts_for_revision_end_in_tx(conn, work_item_id, reason, false)
}

pub(crate) fn rearm_remediation_attempt_for_restarted_revision_in_tx(
    conn: &Connection,
    revision_task_id: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE ci_remediations
            SET status         = 'pending',
                failure_reason = NULL,
                finished_at    = NULL
          WHERE id = (
                SELECT c.id FROM ci_remediations c
                 WHERE c.revision_task_id = ?1
                   AND c.status = 'failed'
                   AND NOT EXISTS (
                       SELECT 1 FROM ci_remediations newer
                        WHERE newer.work_item_id = c.work_item_id
                          AND newer.id != c.id
                          AND (newer.status IN ('pending', 'running')
                               OR newer.created_at > c.created_at
                               OR (newer.created_at = c.created_at AND newer.id > c.id))
                   )
                 ORDER BY c.created_at DESC, c.id DESC
                 LIMIT 1
          )",
        [revision_task_id],
    )?;
    conn.execute(
        "UPDATE conflict_resolutions
            SET status         = 'pending',
                failure_reason = NULL,
                finished_at    = NULL
          WHERE id = (
                SELECT cr.id FROM conflict_resolutions cr
                 WHERE cr.revision_task_id = ?1
                   AND cr.status = 'failed'
                   AND cr.failure_reason LIKE ?2 || '%'
                   AND NOT EXISTS (
                       SELECT 1 FROM conflict_resolutions newer
                        WHERE newer.work_item_id = cr.work_item_id
                          AND newer.id != cr.id
                          AND newer.event_source NOT IN ('speculative_predicted', ?3)
                          AND (newer.status IN ('pending', 'running')
                               OR newer.created_at > cr.created_at
                               OR (newer.created_at = cr.created_at AND newer.id > cr.id))
                   )
                 ORDER BY cr.created_at DESC, cr.id DESC
                 LIMIT 1
          )",
        params![
            revision_task_id,
            CONFLICT_AGENT_REVISION_FAILED_PREFIX,
            crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
        ],
    )?;
    Ok(())
}

fn is_superseded_ci_abandon_reason(reason: Option<&str>) -> bool {
    matches!(
        reason.map(str::trim),
        Some(
            "merge_queue_trigger_superseded"
                | "new_head_sha_inflight"
                | "superseded_by_resolved_ci"
                | "superseded_by_conflict"
                | "superseded_by_merge_rebase"
                | "superseded_by_newer_attempt"
                | "pr_merged"
                | "verified_requeue"
        )
    )
}

impl WorkDb {
    /// Add current card state to a compact row; never attach diagnostic blobs.
    pub fn remediation_entry(&self, mut row: EngineAttemptListEntry) -> EngineAttemptListEntry {
        if matches!(row.kind.as_str(), "ci" | "ci_state")
            && let Some(id) = row.work_item_id.as_deref()
        {
            match self.ci_budget_snapshot(id) {
                Ok(Some(budget)) => {
                    row.extra.insert("attempts_used".into(), budget.used.to_string());
                    row.extra.insert("budget".into(), budget.effective.to_string());
                    match self.count_granted_ci_attempts(id) {
                        Ok(granted) => {
                            row.extra.insert("attempts_granted".into(), granted.to_string());
                        }
                        Err(err) => tracing::warn!(%err, "could not project granted CI attempts"),
                    }
                    if row.kind == "ci" {
                        // The uncleared blocked signals are the authoritative
                        // card state (the same source as the open-PR
                        // snapshot), so a terminal attempt pushed without a
                        // preceding start still sets or clears the chip.
                        match self.ci_card_state(id) {
                            Ok(card_state) => {
                                row.extra.insert("card_state".into(), card_state.into());
                            }
                            Err(err) => tracing::warn!(%err, "could not project ci card state"),
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "could not project remediation budget"),
            }
            if row.kind == "ci" && !row.extra.contains_key("repair_stopped") {
                match self.ci_repair_stopped_for_attempt(&row) {
                    Ok(stopped) => {
                        row.extra
                            .insert("repair_stopped".into(), if stopped { "true" } else { "false" }.into());
                    }
                    Err(err) => tracing::warn!(%err, "could not project ci repair_stopped state"),
                }
            }
        }
        row
    }

    fn ci_repair_stopped_value(
        row: &EngineAttemptListEntry,
        heads: Option<(Option<String>, Option<String>, Option<String>)>,
    ) -> bool {
        let ended_without_fix = match row.status.as_str() {
            "failed" => true,
            "abandoned" => !is_superseded_ci_abandon_reason(row.failure_reason.as_deref()),
            _ => false,
        };
        if !ended_without_fix {
            return false;
        }
        if let Some((Some(trigger), before_commit_sha, Some(pr_head_sha))) = heads
            && !trigger.starts_with("trunk:")
            && before_commit_sha.as_deref() != Some(trigger.as_str())
        {
            return crate::merge_queue_rebounce_pr_head(&trigger).trim() == pr_head_sha;
        }
        true
    }

    fn attach_ci_repair_stopped(conn: &rusqlite::Connection, rows: &mut [EngineAttemptListEntry]) -> Result<()> {
        let ids: Vec<String> = rows
            .iter()
            .filter(|row| row.kind == "ci")
            .map(|row| row.id.clone())
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            "SELECT cr.id,
                    NULLIF(TRIM(cr.head_sha_at_trigger), ''),
                    NULLIF(TRIM(cr.before_commit_sha), ''),
                    NULLIF(TRIM(t.pr_head_sha), '')
             FROM ci_remediations cr
             JOIN tasks t ON t.id = cr.work_item_id
             WHERE cr.id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut heads_by_id = HashMap::new();
        let mapped = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ),
            ))
        })?;
        for row in mapped {
            let (id, heads) = row?;
            heads_by_id.insert(id, heads);
        }
        for row in rows.iter_mut().filter(|row| row.kind == "ci") {
            let stopped = Self::ci_repair_stopped_value(row, heads_by_id.get(&row.id).cloned());
            row.extra
                .insert("repair_stopped".into(), if stopped { "true" } else { "false" }.into());
        }
        Ok(())
    }

    fn ci_repair_stopped_for_attempt(&self, row: &EngineAttemptListEntry) -> Result<bool> {
        let ended_without_fix = match row.status.as_str() {
            "failed" => true,
            "abandoned" => !is_superseded_ci_abandon_reason(row.failure_reason.as_deref()),
            _ => false,
        };
        if !ended_without_fix {
            return Ok(false);
        }
        let conn = self.connect()?;
        let heads: Option<(Option<String>, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT NULLIF(TRIM(cr.head_sha_at_trigger), ''),
                        NULLIF(TRIM(cr.before_commit_sha), ''),
                        NULLIF(TRIM(t.pr_head_sha), '')
                 FROM ci_remediations cr
                 JOIN tasks t ON t.id = cr.work_item_id
                 WHERE cr.id = ?1",
                params![row.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(Self::ci_repair_stopped_value(row, heads))
    }

    /// Chip state for a PR's CI failure, derived from uncleared
    /// `task_blocked_signals` (not the scalar `blocked_reason`, which is only
    /// kept while the parent is `blocked`): exhausted, then in_flight, then clear.
    pub fn ci_card_state(&self, work_item_id: &str) -> Result<&'static str> {
        let conn = self.connect()?;
        let (exhausted, failing) = conn.query_row(
            &format!("SELECT {CI_SIGNAL_EXISTS_COLUMNS} FROM tasks t WHERE t.id = ?1"),
            params![work_item_id],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
        )?;
        Ok(ci_card_state_label(exhausted, failing))
    }

    /// The newest CI attempt recorded for this PR, whatever its status. The
    /// card follows the newest attempt, so this is the row to publish when
    /// the engine's view of the PR's CI failure changes.
    pub fn latest_ci_remediation_for_pr(&self, work_item_id: &str, pr_url: &str) -> Result<Option<CiRemediation>> {
        let conn = self.connect()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM ci_remediations WHERE work_item_id = ?1 AND pr_url = ?2
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                params![work_item_id, pr_url],
                |r| r.get(0),
            )
            .optional()?;
        match id {
            Some(id) => query_ci_remediation(&conn, &id),
            None => Ok(None),
        }
    }

    /// Latest compact attempt per kind for each current, nonterminal PR.
    /// Unlike history, this has no arbitrary row cap: every open card must
    /// recover after a missed push. No diagnosis/log columns are selected.
    pub fn open_remediation_state(&self) -> Result<Vec<EngineAttemptListEntry>> {
        let conn = self.connect()?;
        let mut out = Vec::new();
        let conflict_filter = format!(
            "AND latest.event_source != '{}'",
            crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE
        );
        for (table, kind, extra_column, extra_where) in [
            ("conflict_resolutions", "conflict", "NULL", conflict_filter.as_str()),
            ("ci_remediations", "ci", "a.attempt_kind", ""),
        ] {
            let sql = format!(
                "SELECT a.id, a.product_id, a.work_item_id, a.pr_url, a.status,
                        a.failure_reason, a.created_at, a.started_at, a.finished_at,
                        a.revision_task_id, {extra_column}
                 FROM tasks t JOIN {table} a ON a.id = (
                     SELECT latest.id FROM {table} latest
                     WHERE latest.work_item_id = t.id AND latest.pr_url = t.pr_url
                       {extra_where}
                     ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1)
                 WHERE t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')
                   AND t.pr_url = a.pr_url

                 ORDER BY a.created_at DESC, a.id DESC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| {
                let mut extra = std::collections::BTreeMap::new();
                if let Some(id) = r.get::<_, Option<String>>(9)? {
                    extra.insert("revision_task_id".into(), id);
                }
                if let Some(attempt_kind) = r.get::<_, Option<String>>(10)? {
                    extra.insert("attempt_kind".into(), attempt_kind);
                }
                Ok(EngineAttemptListEntry {
                    id: r.get(0)?,
                    product_id: r.get(1)?,
                    work_item_id: r.get(2)?,
                    pr_url: r.get(3)?,
                    status: r.get(4)?,
                    failure_reason: r.get(5)?,
                    created_at: r.get(6)?,
                    started_at: r.get(7)?,
                    finished_at: r.get(8)?,
                    kind: kind.into(),
                    extra,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        // Failure chips are task signals, including exhausted PRs that have
        // no active attempt. Include an authoritative state row for each PR.
        let mut stmt = conn.prepare(&format!(
            "SELECT t.id, t.product_id, t.pr_url, t.created_at,
                    {CI_SIGNAL_EXISTS_COLUMNS}
             FROM tasks t
             WHERE t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived') AND t.kind != 'revision' AND t.pr_url IS NOT NULL
                    AND {binds}",
            binds = super::review_scope_gate::binds_pr_lifecycle_sql("t.created_via"),
        ))?;
        let rows = stmt.query_map([], |r| {
            let id: String = r.get(0)?;
            let exhausted: bool = r.get(4)?;
            let failing: bool = r.get(5)?;
            Ok(EngineAttemptListEntry {
                id: format!("ci_state:{id}"),
                work_item_id: Some(id),
                product_id: r.get(1)?,
                pr_url: r.get(2)?,
                created_at: r.get(3)?,
                kind: "ci_state".into(),
                status: ci_card_state_label(exhausted, failing).into(),
                failure_reason: None,
                started_at: None,
                finished_at: None,
                // attempts_used/budget are filled by `remediation_entry`.
                extra: Default::default(),
            })
        })?;
        for row in rows {
            out.push(row?);
        }
        // WorkDb shares one mutex-protected connection. Project repair_stopped
        // for every CI row on this snapshot connection, then release it before
        // the budget projection borrows it again.
        drop(stmt);
        if let Err(err) = Self::attach_ci_repair_stopped(&conn, &mut out) {
            tracing::warn!(%err, "could not batch-project ci repair_stopped state");
        }
        drop(conn);
        Ok(out.into_iter().map(|row| self.remediation_entry(row)).collect())
    }

    /// True when `attempt` is a `failed` agent-revision conflict attempt that
    /// should be retried under the churn guard rather than treated as a
    /// permanent remediation stop.
    pub fn is_retryable_failed_conflict_attempt(&self, attempt: &ConflictResolution) -> bool {
        is_retryable_failed_conflict_attempt(attempt)
    }

    /// True when `attempt_id` has an agent revision that failed without
    /// producing a head SHA (as opposed to an engine-restart orphan or
    /// unstarted/completed stale revision).
    pub fn conflict_attempt_agent_revision_failed(&self, attempt_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Some(attempt) = query_conflict_resolution(&conn, attempt_id)? else {
            return Ok(false);
        };
        let Some(rev_id) = attempt.revision_task_id.as_deref() else {
            return Ok(false);
        };
        agent_conflict_revision_failed_without_head(&conn, attempt_id, rev_id)
    }

    /// Release the `(work_item_id, base_sha_at_trigger, head_sha_before)` UNIQUE
    /// slot on a retryable `failed` agent-revision conflict attempt (preserving
    /// `observed_base_sha` and `status = 'failed'`) so `conflict_watch` can
    /// insert a churn-guarded retry row.
    pub fn release_retryable_failed_conflict_key(&self, attempt_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET observed_base_sha   = COALESCE(observed_base_sha, base_sha_at_trigger),
                    base_sha_at_trigger = NULL
              WHERE id = ?1
                AND status = 'failed'
                AND failure_reason LIKE ?2 || '%'
                AND base_sha_at_trigger IS NOT NULL",
            params![attempt_id, CONFLICT_AGENT_REVISION_FAILED_PREFIX],
        )?;
        tx.commit()?;
        Ok(rows > 0)
    }

    /// Mark an active agent-revision conflict attempt `failed` and release its
    /// UNIQUE trigger key in one transaction so `conflict_watch` can retry per
    /// the merge flow without marking the attempt `abandoned`.
    pub fn mark_conflict_agent_revision_failed_for_retry(
        &self,
        attempt_id: &str,
        cause: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let reason = if cause.starts_with(CONFLICT_AGENT_REVISION_FAILED_PREFIX) {
            cause.to_owned()
        } else {
            format!("{CONFLICT_AGENT_REVISION_FAILED_PREFIX}{cause}")
        };
        let pushed = pushed_head_for_revision_attempt(&tx, "conflict_resolutions", attempt_id)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET status              = 'failed',
                    failure_reason      = ?2,
                    head_sha_after      = COALESCE(?3, head_sha_after),
                    observed_base_sha   = COALESCE(observed_base_sha, base_sha_at_trigger),
                    base_sha_at_trigger = NULL,
                    resolved_by_rung    = NULL,
                    finished_at         = COALESCE(finished_at, ?4)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, reason, pushed.as_deref(), now],
        )?;
        let updated = if rows > 0 {
            query_conflict_resolution(&tx, attempt_id)?
        } else {
            None
        };
        tx.commit()?;
        Ok(updated)
    }

    /// Recover stuck `pending`/`running` `ci_remediations` rows on evaluation
    /// when their linked revision has finished/died or when CI is now failing
    /// on a head past `head_sha_at_trigger` after the revision finished.
    pub fn recover_stuck_ci_remediations(
        &self,
        work_item_id: &str,
        current_failing_head_sha: Option<&str>,
    ) -> Result<Vec<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let now_secs: i64 = now.parse().unwrap_or(0);
        let current_head = current_failing_head_sha.map(str::trim).filter(|s| !s.is_empty());
        let active_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id
                   FROM ci_remediations
                  WHERE work_item_id = ?1
                    AND status IN ('pending', 'running')
                  ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([work_item_id], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut active = Vec::with_capacity(active_ids.len());
        for id in active_ids {
            if let Some(row) = query_ci_remediation(&tx, &id)? {
                active.push(row);
            }
        }
        let mut recovered = Vec::new();
        for attempt in active {
            if let Some(rev_id) = attempt.revision_task_id.as_deref() {
                if crate::conflict_res::is_conflict_revision_running_or_queued_on(&tx, rev_id)? {
                    continue;
                }
                let rev = query_task(&tx, rev_id)?;
                let rev_in_review = rev
                    .as_ref()
                    .is_some_and(|t| t.deleted_at.is_none() && t.status == TaskStatus::InReview);
                let pushed = pushed_head_for_revision_attempt(&tx, "ci_remediations", &attempt.id)?;
                let is_queue = boss_engine_storage_values::ci_contract::is_queue_side_failure_kind(
                    attempt.failure_kind.as_deref(),
                );
                let trigger_head = crate::merge_queue_rebounce_pr_head(&attempt.head_sha_at_trigger).trim();

                if rev_in_review {
                    if is_queue {
                        // A queue-side fix rests in `in_review` awaiting clean-probe retirement
                        // unless branch CI itself is now failing on the revision's pushed head.
                        let pushed_head_failed = match (pushed.as_deref(), current_head) {
                            (Some(p), Some(cur)) => p == cur,
                            _ => false,
                        };
                        if !pushed_head_failed {
                            continue;
                        }
                    } else if pushed.is_some() && current_head.is_none_or(|cur| cur == trigger_head) {
                        // GitHub probe has not yet caught up to the revision's pushed head.
                        continue;
                    }
                }

                let inferred_head = if pushed.is_none()
                    && !is_queue
                    && let Some(cur) = current_head
                    && cur != trigger_head
                {
                    let ran_from_trigger: bool = tx.query_row(
                        "SELECT EXISTS (
                            SELECT 1 FROM work_executions
                             WHERE work_item_id = ?1
                               AND TRIM(COALESCE(pr_head_before, '')) = ?2
                        )",
                        params![rev_id, trigger_head],
                        |row| row.get(0),
                    )?;
                    ran_from_trigger.then(|| cur.to_owned())
                } else {
                    None
                };
                let final_head = pushed.or(inferred_head);
                let reason = if rev_in_review && final_head.is_some() {
                    "pushed_head_ci_failed"
                } else if final_head.is_some() {
                    "revision_finished_without_green_ci"
                } else {
                    "revision_finished_without_push"
                };
                let changed = tx.execute(
                    "UPDATE ci_remediations
                        SET status         = 'failed',
                            failure_reason = ?2,
                            head_sha_after = COALESCE(?3, head_sha_after),
                            finished_at    = COALESCE(finished_at, ?4)
                      WHERE id = ?1
                        AND status IN ('pending', 'running')",
                    params![attempt.id, reason, final_head.as_deref(), now],
                )?;
                if changed > 0
                    && let Some(updated) = query_ci_remediation(&tx, &attempt.id)?
                {
                    recovered.push(updated);
                }
            } else if attempt.attempt_kind == "fix" {
                let created_secs: i64 = attempt.created_at.parse().unwrap_or(0);
                let min_age = crate::conflict_res::UNDISPATCHED_REVISION_GRACE_SECS
                    .max(crate::ci_remediation_insert::GRANT_CI_FIX_GATHER_BUDGET_SECS);
                let live_bespoke: bool = tx.query_row(
                    "SELECT EXISTS (
                        SELECT 1 FROM work_executions
                         WHERE work_item_id = ?1
                           AND kind = 'ci_remediation'
                           AND status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                    )",
                    [work_item_id],
                    |row| row.get(0),
                )?;
                if !live_bespoke && now_secs.saturating_sub(created_secs) > min_age {
                    let changed = tx.execute(
                        "UPDATE ci_remediations
                            SET status         = 'abandoned',
                                failure_reason = 'unstamped_fix_attempt_stale',
                                finished_at    = COALESCE(finished_at, ?2)
                          WHERE id = ?1
                            AND status IN ('pending', 'running')
                            AND revision_task_id IS NULL",
                        params![attempt.id, now],
                    )?;
                    if changed > 0 {
                        crate::ci_superseded_budget::refund_in_tx(&tx, &attempt.id)?;
                        if let Some(updated) = query_ci_remediation(&tx, &attempt.id)? {
                            recovered.push(updated);
                        }
                    }
                }
            }
        }
        tx.commit()?;
        Ok(recovered)
    }
}
