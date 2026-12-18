//! Clearing owners for review-cycle holds, exhausted CI and reaped batches.
//! The runtime flag is mirrored into metadata so transactional writers share it.

use super::*;
use boss_engine_storage_values::attention_kinds::{
    CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
};

pub(super) const MIGRATION_ID: &str = "20261215_2242_attention_signal_clears";
const ENABLED_SQL: &str = "COALESCE((SELECT value = 'true' FROM metadata WHERE key = 'attention_signal_clears'), 0)";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(&format!("SELECT {ENABLED_SQL}"), [], |row| row.get(0))?)
}

// Both scopes occur in existing signals. Keep the history and record the
// positive evidence, including the actor on a deliberate retry.
fn resolve(conn: &Connection, item: &str, kind: &str, evidence: &str) -> Result<usize> {
    require_registered_attention_kind(kind)?;
    Ok(conn.execute(
        "UPDATE work_attention_items
         SET status = 'resolved', resolved_at = ?3,
             body_markdown = body_markdown || char(10) || char(10) || 'Resolved: ' || ?4
         WHERE status = 'open' AND kind = ?2
           AND (work_item_id = ?1 OR execution_id IN
                (SELECT id FROM work_executions WHERE work_item_id = ?1))",
        params![item, kind, now_string(), evidence],
    )?)
}

pub(crate) fn ci_retried(conn: &Connection, item: &str, actor: &str) -> Result<()> {
    if enabled(conn)? {
        resolve(
            conn,
            item,
            CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND,
            &format!("CI retried by {actor}."),
        )?;
    }
    Ok(())
}

pub(crate) fn ci_green(conn: &Connection, item: &str, head: Option<&str>, state: &str) -> Result<usize> {
    if state != "success" || head.is_none_or(|head| head.trim().is_empty()) || !enabled(conn)? {
        return Ok(0);
    }
    let current: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_head_sha = ?2
         AND ci_observed_head_sha = ?2 AND ci_required_state = 'success')",
        params![item, head],
        |row| row.get(0),
    )?;
    if current {
        resolve(
            conn,
            item,
            CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND,
            "Required checks are green on the current PR head.",
        )
    } else {
        Ok(0)
    }
}

pub(crate) fn pr_ended(conn: &Connection, root: &str) -> Result<usize> {
    if !enabled(conn)? {
        return Ok(0);
    }
    let mut resolved = 0;
    for item in std::iter::once(root.to_owned()).chain(collect_chain_revision_ids_including_deleted(conn, root)?) {
        resolved += resolve(
            conn,
            &item,
            PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
            "The PR merged or closed.",
        )?;
    }
    Ok(resolved)
}

/// A real later review of the same chain supersedes the hold. A queued
/// reviewer, a pre-start failure, or an unrelated implementation does not.
pub(crate) fn review_started(conn: &Connection, item: &str) -> Result<usize> {
    if !enabled(conn)? {
        return Ok(0);
    }
    let root = get_chain_root_task(conn, item)?.map_or_else(|| item.to_owned(), |task| task.id);
    let family: Vec<_> = std::iter::once(root.clone())
        .chain(collect_chain_revision_ids_including_deleted(conn, &root)?)
        .collect();
    Ok(conn.execute(
        "UPDATE work_attention_items SET status = 'resolved', resolved_at = ?3,
             body_markdown = body_markdown || char(10) || char(10) || 'Resolved: A later review started.'
         WHERE status = 'open' AND kind = ?1
           AND (work_item_id IN (SELECT value FROM json_each(?2)) OR execution_id IN
                (SELECT id FROM work_executions WHERE work_item_id IN (SELECT value FROM json_each(?2))))
           AND EXISTS (
             SELECT 1 FROM work_runs r JOIN work_executions e ON e.id = r.execution_id
             WHERE e.work_item_id IN (SELECT value FROM json_each(?2)) AND e.kind = 'pr_review'
               AND e.id IS NOT work_attention_items.execution_id
               AND r.started_at IS NOT NULL AND e.started_at IS NOT NULL
               AND CAST(r.started_at AS INTEGER) >=
                   CAST(COALESCE(work_attention_items.last_raised_at, work_attention_items.created_at) AS INTEGER)
           )",
        params![
            PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
            serde_json::to_string(&family)?,
            now_string()
        ],
    )?)
}

/// Backstop for old rows and evidence that arrived while the flag was off.
pub(crate) fn reconcile(conn: &Connection) -> Result<usize> {
    if !enabled(conn)? {
        return Ok(0);
    }
    let items: Vec<(String, String)> = conn
        .prepare(
            "SELECT DISTINCT COALESCE(a.work_item_id, e.work_item_id), a.kind
         FROM work_attention_items a LEFT JOIN work_executions e ON e.id = a.execution_id
         WHERE a.status = 'open' AND a.kind IN (?1, ?2)",
        )?
        .query_map(
            params![
                PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
                CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut resolved = 0;
    for (item, kind) in items {
        let ended: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND (deleted_at IS NOT NULL OR status IN ('done', 'archived')))",
            [&item], |row| row.get(0),
        )?;
        if ended {
            resolved += resolve(conn, &item, &kind, "The work item ended.")?;
        } else if kind == PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND {
            resolved += review_started(conn, &item)?;
        }
    }
    Ok(resolved)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the live default-off flag, including unset back to its default.
    pub fn set_attention_signal_clears(&self, enabled: bool) -> Result<()> {
        self.set_metadata("attention_signal_clears", if enabled { "true" } else { "false" })
    }

    /// A provider accepted a deliberate CI retry. This clears the signal only;
    /// it does not reset the remediation attempts counter or alter owner decisions.
    pub fn resolve_ci_exhausted_after_job_retry(&self, pr_url: &str, actor: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if enabled(&tx)? {
            let items: Vec<String> = tx
                .prepare("SELECT id FROM tasks WHERE pr_url = ?1")?
                .query_map([pr_url], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for item in items {
                ci_retried(&tx, &item, actor)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// Every task-ending writer, including deletion and archival, runs this in
/// its own transaction. Only these two kinds opt in; other lifecycles retain
/// their existing owners. The migration itself makes no data changes.
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE TRIGGER IF NOT EXISTS attention_signal_item_ended
         AFTER UPDATE OF status, deleted_at ON tasks
         WHEN {ENABLED_SQL} AND (NEW.status IN ('done', 'archived') OR NEW.deleted_at IS NOT NULL)
         BEGIN
           UPDATE work_attention_items SET status = 'resolved', resolved_at = strftime('%s', 'now'),
             body_markdown = body_markdown || char(10) || char(10) || 'Resolved: The work item ended.'
           WHERE status = 'open' AND kind IN ('{cycle}', '{ci}')
             AND (work_item_id = NEW.id OR execution_id IN
                  (SELECT id FROM work_executions WHERE work_item_id = NEW.id));
         END;",
        cycle = PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
        ci = CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND,
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests;
