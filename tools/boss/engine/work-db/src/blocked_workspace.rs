//! Durable workspace handoff after a worker explicitly declares itself blocked.
use super::*;

/// Resolve the most recent terminal execution of a prior conflict-resolution
/// revision on the same PR and `head_sha` when `work_item_id` is itself a
/// `merge-conflict:` revision. Each conflict retry spawns a fresh revision
/// task, so same-`work_item_id` lookups alone miss the workspace and
/// `preserved/<exec>` tip left by the previous attempt.
pub(super) fn prior_conflict_revision_execution_id(
    conn: &Connection,
    work_item_id: &str,
    exclude_execution_id: &str,
    max_created_at: Option<&str>,
    require_preserved_or_lease: bool,
) -> Result<Option<String>> {
    let created_via: Option<String> = conn
        .query_row(
            "SELECT created_via FROM tasks WHERE id = ?1 AND kind = 'revision'",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(attempt_id) = created_via
        .as_deref()
        .and_then(|s| s.strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX))
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let Some((parent_id, pr_url, head_sha_before)) = conn
        .query_row(
            "SELECT work_item_id, pr_url, head_sha_before FROM conflict_resolutions WHERE id = ?1",
            [attempt_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT we.id
               FROM work_executions we
              WHERE we.work_item_id IN (
                    SELECT p.revision_task_id
                      FROM conflict_resolutions p
                     WHERE p.work_item_id = ?1
                       AND p.pr_url = ?2
                       AND (?3 IS NULL OR p.head_sha_before = ?3)
                       AND p.revision_task_id IS NOT NULL
                    UNION
                    SELECT t.id
                      FROM conflict_resolutions p
                      JOIN tasks t
                        ON t.created_via = ?8 || p.id
                     WHERE p.work_item_id = ?1
                       AND p.pr_url = ?2
                       AND (?3 IS NULL OR p.head_sha_before = ?3)
                       AND t.kind = 'revision'
                  )
                AND we.work_item_id != ?4
                AND we.id != ?5
                AND we.kind = 'revision_implementation'
                AND (?6 IS NULL OR we.created_at <= ?6)
                AND we.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                AND (?7 = 0
                     OR (we.preserved_commit_id IS NOT NULL AND we.preserved_commit_id != '')
                     OR (we.cube_lease_id IS NOT NULL AND we.cube_lease_id != ''))
              ORDER BY we.created_at DESC, we.rowid DESC
              LIMIT 1",
            params![
                parent_id,
                pr_url,
                head_sha_before,
                work_item_id,
                exclude_execution_id,
                max_created_at,
                i64::from(require_preserved_or_lease),
                CREATED_VIA_MERGE_CONFLICT_PREFIX,
            ],
            |row| row.get(0),
        )
        .optional()?)
}

/// Only the immediate predecessor of this item (or of the preceding conflict
/// attempt on the same PR head) is eligible. A terminal status alone, an input
/// preference, or an older blocked run is not recovery evidence.
pub(super) fn blocked_workspace_predecessor(
    conn: &Connection,
    work_item_id: &str,
    exclude_execution_id: &str,
) -> Result<Option<WorkExecution>> {
    let id: Option<String> = conn
        .query_row(
            "SELECT id FROM work_executions WHERE work_item_id = ?1 AND id != ?2 AND kind <> 'progression'
         ORDER BY created_at DESC, id DESC LIMIT 1",
            params![work_item_id, exclude_execution_id],
            |row| row.get(0),
        )
        .optional()?;
    let id = match id {
        Some(id) => Some(id),
        None => prior_conflict_revision_execution_id(conn, work_item_id, exclude_execution_id, None, false)?,
    };
    let Some(id) = id else { return Ok(None) };
    let blocked: bool = conn.query_row(
        "SELECT COALESCE(run_done_outcome = 'blocked', 0) FROM work_executions WHERE id = ?1",
        [&id],
        |row| row.get(0),
    )?;
    Ok(query_execution(conn, &id)?.filter(|e| {
        blocked && e.status.is_terminal() && e.preferred_workspace_id.as_deref().is_some_and(|id| !id.is_empty())
    }))
}
