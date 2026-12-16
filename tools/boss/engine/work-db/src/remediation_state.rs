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

pub(crate) fn is_superseded_ci_abandon_reason(reason: Option<&str>) -> bool {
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
}
