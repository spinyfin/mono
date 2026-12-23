//! Moving a card to `blocked: deletion_signoff`: the person-facing gate on a
//! rebase that removed something a merged parent had added.

use super::super::*;

fn halted_signoff_deletions(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    attempt_id: Option<&str>,
) -> Vec<String> {
    let recorded: Option<Option<String>> = if let Some(attempt_id) = attempt_id {
        conn.query_row(
            "SELECT json_extract(value, '$.deletions') FROM conflict_resolutions cr,
                    json_each(COALESCE(cr.ladder_outcomes, '[]'))
             WHERE cr.id = ?1
               AND json_extract(value, '$.outcome') = 'halted_for_signoff'
             ORDER BY json_extract(value, '$.recorded_at') DESC LIMIT 1",
            [attempt_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
    } else {
        conn.query_row(
            "SELECT json_extract(value, '$.deletions') FROM conflict_resolutions cr,
                    json_each(COALESCE(cr.ladder_outcomes, '[]'))
             WHERE cr.work_item_id = ?1 AND cr.pr_url = ?2
               AND json_extract(value, '$.outcome') = 'halted_for_signoff'
             ORDER BY cr.created_at DESC, cr.id DESC LIMIT 1",
            params![work_item_id, pr_url],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
    };
    recorded
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn deletion_signoff_blocked_detail(deletions: &[String]) -> String {
    if deletions.is_empty() {
        "Rebase halted for operator sign-off of a merged-parent deletion. Move the task back to Review to sign off, or restore the removed surface.".to_owned()
    } else {
        format!(
            "Rebase halted for operator sign-off: merged-parent deletion of {}. Move the task back to Review to sign off, or restore the surface.",
            deletions.join(", ")
        )
    }
}

pub(crate) fn mark_deletion_signoff_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    live_deletions: Option<&[String]>,
    attempt_id: Option<&str>,
) -> Result<Option<Task>> {
    mark_deletion_signoff_with_takeover_in_tx(conn, work_item_id, pr_url, live_deletions, attempt_id, false)
}

pub(super) fn mark_deletion_signoff_with_takeover_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    live_deletions: Option<&[String]>,
    attempt_id: Option<&str>,
    allow_ci_failure_takeover: bool,
) -> Result<Option<Task>> {
    let now = now_string();
    let deletions = live_deletions
        .map(|live| live.to_vec())
        .unwrap_or_else(|| halted_signoff_deletions(conn, work_item_id, pr_url, attempt_id));
    let detail = deletion_signoff_blocked_detail(&deletions);
    let rows = if allow_ci_failure_takeover {
        crate::task_status_audit::execute(
            conn,
            "mark_chore_blocked_deletion_signoff",
            "engine",
            "UPDATE tasks
                SET status             = 'blocked',
                    blocked_reason     = 'deletion_signoff',
                    blocked_detail     = ?4,
                    blocked_attempt_id = NULL,
                    pr_url             = ?2,
                    last_status_actor  = 'engine',
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'blocked'
                AND (
                    blocked_reason = 'merge_conflict'
                    OR (blocked_reason IN ('ci_failure', 'ci_failure_exhausted') AND pr_url = ?2)
                )
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, now, detail],
        )? + crate::task_status_audit::execute(
            conn,
            "mark_chore_blocked_deletion_signoff",
            "engine",
            // A rebase made before queueing a requested merge runs on a card
            // that is still in review.
            "UPDATE tasks
                SET status             = 'blocked',
                    blocked_reason     = 'deletion_signoff',
                    blocked_detail     = ?4,
                    blocked_attempt_id = NULL,
                    last_status_actor  = 'engine',
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'in_review'
                AND pr_url = ?2
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, now, detail],
        )?
    } else {
        crate::task_status_audit::execute(
            conn,
            "mark_chore_blocked_deletion_signoff",
            "engine",
            "UPDATE tasks
                SET status             = 'blocked',
                    blocked_reason     = 'deletion_signoff',
                    blocked_detail     = ?4,
                    blocked_attempt_id = NULL,
                    pr_url             = ?2,
                    last_status_actor  = 'engine',
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'blocked'
                AND blocked_reason = 'merge_conflict'
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, now, detail],
        )?
    };
    crate::merge_conflict_merging::stop(
        conn,
        work_item_id,
        crate::merge_conflict_merging::DELETION_SIGNOFF_REASON,
    )?;
    if rows == 0 {
        return Ok(None);
    }
    let kind = boss_engine_storage_values::attention_kinds::MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND;
    if crate::attention_filing::reraise_open_work_item_attention(conn, work_item_id, kind)?.is_none() {
        crate::workitems::insert_attention_item_row(
            conn,
            &CreateAttentionItemInput {
                work_item_id: Some(work_item_id.to_owned()),
                kind: kind.to_owned(),
                title: boss_engine_storage_values::merge_parent_signoff::SIGNOFF_ATTENTION_TITLE.to_owned(),
                body_markdown: boss_engine_storage_values::merge_parent_signoff::render_signoff_attention_body(
                    &deletions, pr_url,
                ),
                execution_id: None,
                status: None,
                resolved_at: None,
            },
        )?;
    }
    // Leaving the merge_conflict (or taken-over ci_failure) state for
    // deletion_signoff — clear the side-table signal, mirroring
    // `clear_chore_blocked_merge_conflict` / `retarget_blocked_ci_failure_to_merge_conflict`.
    if allow_ci_failure_takeover {
        conn.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason IN ('merge_conflict', 'ci_failure', 'ci_failure_exhausted', 'ci_flaky_retriggered')
                AND cleared_at IS NULL",
            params![work_item_id, now],
        )?;
    } else {
        conn.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason = 'merge_conflict'
                AND cleared_at IS NULL",
            params![work_item_id, now],
        )?;
    }
    let updated = query_task(conn, work_item_id)?
        .with_context(|| format!("unknown task after deletion_signoff flip: {work_item_id}"))?;
    Ok(Some(updated))
}
