//! A merge request remains live while the engine resolves its conflict.
use crate::*;
use boss_protocol::OpenMergeRevision;

pub const RESOLVING_MERGE_CONFLICT: &str = "resolving_conflicts";

/// Abandon reason for an attempt replaced by a fresh one; the merge request survives it.
pub(crate) const SUPERSEDED_STALE_HEAD: &str = "superseded_stale_head";

/// Reason passed to [`stop`] when conflict resolution hands off to a revision.
pub(crate) const HANDED_OFF_TO_REVISION_REASON: &str = "Conflict resolution needs a revision";

/// Reason passed to [`stop`] when repeated conflict attempts trip the churn cap.
pub(crate) const CHURN_STOPPED_REASON: &str =
    "Conflict resolution stopped after repeated attempts — request merge to retry the conflict fix";

/// Reason passed to [`stop`] when a completed mechanical repair hands back to
/// its merge intent while required checks settle.
pub(crate) const WAITING_FOR_REQUIRED_CHECKS_REASON: &str = "Waiting for required checks";

/// Short human wording for the machine reason codes callers pass to [`stop`].
/// Text that is already prose is shown as written.
pub fn human_reason(reason: &str) -> String {
    let code = reason.split(':').next().unwrap_or(reason).trim();
    let is_code = !code.is_empty()
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !is_code {
        return reason.to_owned();
    }
    match code {
        crate::REVISION_CREATE_FAILED_REASON | crate::REVISION_CREATE_TRANSIENT_REASON => {
            "couldn't start a revision to fix the conflict"
        }
        "manual_abandon" => "conflict resolution was stopped manually",
        SUPERSEDED_STALE_HEAD => "the branch changed during conflict resolution",
        "lockfile_regeneration_failed" => "couldn't regenerate the lockfile",
        crate::CHURN_GUARD_REASON => {
            "conflict resolution stopped after repeated attempts — request merge to retry the conflict fix"
        }
        crate::MERGE_REQUEST_LIMIT_REASON => {
            "Boss resolved conflicts ten times for this request; request the merge again"
        }
        crate::REPEATED_DECLARED_BLOCKER_REASON => "conflict resolution hit the same blocker twice",
        _ => "conflict resolution didn't finish",
    }
    .to_owned()
}

pub(crate) fn start(conn: &Connection, id: &str, pr_url: &str, base: &str) -> Result<bool> {
    let prior: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT merge_queue_state, pr_head_sha FROM tasks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (prior_state, prior_head) = prior.unwrap_or((None, None));
    let requested_at: String = conn
        .query_row(
            "SELECT created_at FROM github_merge_intents WHERE work_item_id = ?1 AND status = 'active'",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(now_string);
    // A snapshot taken for another PR never belongs to this request.
    conn.execute(
        "DELETE FROM merge_confirmed_revisions WHERE work_item_id = ?1 AND pr_url != ?2",
        params![id, pr_url],
    )?;
    // The confirmation this request carries: the one already attached to it,
    // else the one taken for the request GitHub accepted (linked to the
    // active intent). Without either (a merge armed directly on GitHub, or a
    // rebound PR) every open revision counts as unconfirmed.
    let (attached, refusal): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT CASE WHEN json_valid(merge_queue_detail)
                    THEN json_extract(merge_queue_detail, '$.confirmation_request_id') END,
                    CASE WHEN json_valid(merge_queue_detail)
                    THEN json_extract(merge_queue_detail, '$.refusal') END
             FROM tasks WHERE id = ?1 AND merge_queue_state = 'resolving_conflicts'",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or((None, None));
    let confirmation_request_id = match attached {
        Some(request) => Some(request),
        None => conn
            .query_row(
                "SELECT c.request_id FROM merge_confirmed_revisions c
                 WHERE c.work_item_id = ?1 AND c.pr_url = ?2
                   AND (EXISTS(SELECT 1 FROM github_merge_intents i WHERE i.id = c.intent_id AND i.status = 'active')
                        OR EXISTS(SELECT 1 FROM merge_intents i WHERE i.id = c.intent_id AND i.status = 'active'))",
                params![id, pr_url],
                |row| row.get(0),
            )
            .optional()?,
    };
    let mut detail = serde_json::json!({
        "source": "conflict_resolution",
        "requested_at": requested_at,
        "status_label": format!("Resolving conflicts with {base}…"),
        "section_order": boss_engine_storage_values::merge_queue_section::QUEUED_NO_POSITION_SECTION_ORDER,
    });
    if let Some(request) = confirmation_request_id {
        detail["confirmation_request_id"] = serde_json::Value::String(request);
    }
    // GitHub's refusal belongs to the standing request, so a rebuild keeps it.
    if let Some(refusal) = refusal {
        detail["refusal"] = serde_json::Value::String(refusal);
    }
    let changed = conn.execute(
        "UPDATE tasks SET merge_queue_state = 'resolving_conflicts', merge_queue_detail = ?3
         WHERE id = ?1 AND pr_url = ?2 AND deleted_at IS NULL
           AND (status = 'in_review' OR (status = 'blocked' AND blocked_reason IN ('merge_conflict', 'ci_failure', 'ci_failure_exhausted')))",
        params![id, pr_url, detail.to_string()],
    )? > 0;
    if changed {
        persist_observed_github_arm(conn, id, pr_url, prior_state.as_deref(), prior_head.as_deref())?;
    }
    Ok(changed)
}

fn persist_observed_github_arm(
    conn: &Connection,
    id: &str,
    pr_url: &str,
    prior_state: Option<&str>,
    prior_head: Option<&str>,
) -> Result<()> {
    if !matches!(prior_state, Some("auto_merge_enabled" | "queued")) {
        return Ok(());
    }
    let direct: bool = conn.query_row(
        "SELECT COALESCE(p.merge_mechanism, 'direct') = 'direct'
         FROM tasks t JOIN products p ON p.id = t.product_id WHERE t.id = ?1",
        [id],
        |row| row.get(0),
    )?;
    if !direct {
        return Ok(());
    }
    let already: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM github_merge_intents WHERE work_item_id = ?1 AND status = 'active')",
        [id],
        |row| row.get(0),
    )?;
    if already {
        return Ok(());
    }
    let head = prior_head.filter(|s| !s.is_empty()).unwrap_or("observed");
    conn.execute(
        "INSERT INTO github_merge_intents (id, work_item_id, pr_url, head_sha, status, created_at)
         VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
        params![next_id("gmi"), id, pr_url, head, now_string()],
    )?;
    Ok(())
}

/// Table holding the open revisions the person confirmed when asking to merge.
/// One row per merge request (`request_id`), bound to the PR it was taken for.
/// `intent_id` links it to the GitHub merge intent once GitHub accepts the
/// request. Rows are dropped only when the request they belong to ends
/// (refused, stopped, cancelled or retired), never by another request's end.
pub(crate) const CONFIRMED_REVISIONS_MIGRATION_ID: &str = "20261118_1200_merge_confirmed_revisions";

pub(crate) fn migrate_confirmed_revisions(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_confirmed_revisions (
            request_id   TEXT PRIMARY KEY,
            work_item_id TEXT NOT NULL,
            pr_url       TEXT NOT NULL,
            revision_ids TEXT NOT NULL,
            intent_id    TEXT,
            created_at   TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_merge_confirmed_revisions_work_item
            ON merge_confirmed_revisions(work_item_id);",
    )?;
    Ok(())
}

fn remember_confirmed_merge_revisions_in_tx(
    conn: &Connection,
    id: &str,
    pr_url: &str,
    revisions: &[OpenMergeRevision],
) -> Result<String> {
    let ids: Vec<&str> = revisions.iter().map(|revision| revision.id.as_str()).collect();
    let request_id = next_id("mreq");
    // A snapshot for another PR can never be used again.
    conn.execute(
        "DELETE FROM merge_confirmed_revisions WHERE work_item_id = ?1 AND pr_url != ?2",
        params![id, pr_url],
    )?;
    conn.execute(
        "INSERT INTO merge_confirmed_revisions (request_id, work_item_id, pr_url, revision_ids, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![request_id, id, pr_url, serde_json::to_string(&ids)?, now_string()],
    )?;
    Ok(request_id)
}

/// Drop one request's confirmation snapshot. Another request's is untouched.
pub(crate) fn forget_confirmed_request(conn: &Connection, request_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM merge_confirmed_revisions WHERE request_id = ?1",
        [request_id],
    )?;
    Ok(())
}

/// Drop every confirmation snapshot of the work item: every request it had
/// has ended (the card was cancelled, or its PR merged or closed).
pub(crate) fn forget_confirmed_revisions(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM merge_confirmed_revisions WHERE work_item_id = ?1", [id])?;
    Ok(())
}

/// Drop the snapshots linked to the work item's intents now in `status`: the
/// requests those intents stood for have ended.
pub(crate) fn forget_confirmed_for_intents(conn: &Connection, id: &str, status: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM merge_confirmed_revisions
         WHERE work_item_id = ?1
           AND intent_id IN (SELECT id FROM github_merge_intents WHERE work_item_id = ?1 AND status = ?2)",
        params![id, status],
    )?;
    Ok(())
}

/// Drop the snapshots linked to one intent.
pub(crate) fn forget_confirmed_for_intent(conn: &Connection, intent_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM merge_confirmed_revisions WHERE intent_id = ?1",
        [intent_id],
    )?;
    Ok(())
}

/// Tie a request's snapshot to the intent GitHub accepted for it. The newest
/// accepted request owns the intent, so a snapshot an earlier request left on
/// the same intent is dropped.
pub(crate) fn link_confirmed_request_to_intent(conn: &Connection, request_id: &str, intent_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE merge_confirmed_revisions SET intent_id = ?2 WHERE request_id = ?1",
        params![request_id, intent_id],
    )?;
    conn.execute(
        "DELETE FROM merge_confirmed_revisions WHERE intent_id = ?2 AND request_id != ?1",
        params![request_id, intent_id],
    )?;
    Ok(())
}

/// The snapshot of the live request: the one the resolving card names, or the
/// one linked to the active standing merge request, and only when it was taken
/// for the PR the card is bound to.
fn confirmed_revision_ids(conn: &Connection, id: &str) -> Result<Option<Vec<String>>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT c.revision_ids FROM merge_confirmed_revisions c
             INNER JOIN tasks t ON t.id = c.work_item_id AND t.pr_url = c.pr_url
             WHERE c.work_item_id = ?1
               AND ((t.merge_queue_state = 'resolving_conflicts'
                     AND CASE WHEN json_valid(t.merge_queue_detail)
                         THEN json_extract(t.merge_queue_detail, '$.confirmation_request_id') = c.request_id
                         ELSE 0 END)
                    OR EXISTS(SELECT 1 FROM merge_intents i
                              WHERE i.id = c.intent_id AND i.work_item_id = c.work_item_id
                                AND i.pr_url = c.pr_url AND i.status = 'active'))",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.and_then(|ids| serde_json::from_str(&ids).ok()))
}

fn is_disarm_failure_label(label: &str) -> bool {
    label.contains("couldn't withdraw the merge") || label.contains("couldn't turn off auto-merge")
}

fn restore_paused_merge_label(conn: &Connection, id: &str) -> Result<bool> {
    let current: Option<String> = conn
        .query_row(
            "SELECT merge_queue_detail FROM tasks
             WHERE id = ?1
               AND CASE WHEN json_valid(merge_queue_detail)
                   THEN json_extract(merge_queue_detail, '$.disarm_error') IS NOT NULL
                     OR json_extract(merge_queue_detail, '$.disarm_empty_probe') IS NOT NULL
                   ELSE 0 END",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(text) = current else {
        return Ok(false);
    };
    let mut detail: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}));
    let paused = detail.get("paused_label").and_then(|v| v.as_str()).map(str::to_owned);
    let status = detail.get("status_label").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(paused) = paused {
        detail["status_label"] = serde_json::Value::String(paused);
    } else if is_disarm_failure_label(status)
        && let Some(obj) = detail.as_object_mut()
    {
        obj.remove("status_label");
    }
    if let Some(obj) = detail.as_object_mut() {
        obj.remove("disarm_error");
        obj.remove("disarm_empty_probe");
    }
    Ok(conn.execute(
        "UPDATE tasks SET merge_queue_detail = ?2 WHERE id = ?1",
        params![id, detail.to_string()],
    )? > 0)
}

fn truncate_disarm_error(error: &str) -> String {
    let one_line = error.lines().next().unwrap_or(error).trim();
    let mut truncated = String::new();
    for (i, ch) in one_line.chars().enumerate() {
        if i >= DISARM_ERROR_LABEL_MAX {
            truncated.push('…');
            break;
        }
        truncated.push(ch);
    }
    truncated
}

/// Intent status for a request stopped while GitHub still had a queued or
/// automatic merge: the engine still owes GitHub a withdrawal before the
/// stop is real.
pub const DISARM_PENDING: &str = "disarm_pending";

/// Intent status for a request retired because GitHub auto-merge could not be
/// turned back on for it.
const REARM_FAILED: &str = "rearm_failed";

/// Card label for a PR GitHub merged before auto-merge could be turned off.
const MERGED_BEFORE_DISARM_LABEL: &str = "Merged on GitHub before auto-merge could be turned off";

const DISARM_ERROR_LABEL_MAX: usize = 120;

/// End the standing merge request. If GitHub had accepted the request (an
/// active intent exists) a queued or automatic merge may still be armed, so
/// the intent becomes [`DISARM_PENDING`] and the merge poller withdraws it.
/// The readable explanation stays in `merge_queue_detail`; `blocked_detail`
/// is only filled for a blocked row that has none.
pub(crate) fn stop(conn: &Connection, id: &str, reason: &str) -> Result<bool> {
    if reason == "manual_abandon" {
        crate::merge_intent_continuation::pause_for_review(
            conn,
            id,
            boss_protocol::MERGE_INTENT_REASON_RESOLUTION_STOPPED,
            "Merge cancelled: conflict resolution was stopped manually.",
        )?;
    }
    let human = human_reason(reason);
    let (refusal, standing_request): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT CASE WHEN json_valid(merge_queue_detail)
                    THEN json_extract(merge_queue_detail, '$.refusal') END,
                    CASE WHEN json_valid(merge_queue_detail)
                    THEN json_extract(merge_queue_detail, '$.confirmation_request_id') END
             FROM tasks
             WHERE id = ?1
               AND (merge_queue_state = 'resolving_conflicts'
                    OR (merge_queue_state IS NULL
                        AND CASE WHEN json_valid(merge_queue_detail)
                            THEN json_extract(merge_queue_detail, '$.source') = 'conflict_resolution'
                            ELSE 0 END))",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or((None, None));
    let paused = format!("Merge paused: {human}");
    let mut detail = serde_json::json!({
        "source": "conflict_resolution",
        "status_label": paused,
        "paused_label": paused,
    });
    if let Some(refusal) = refusal {
        detail["refusal"] = serde_json::Value::String(refusal);
    }
    let detail = detail.to_string();
    let changed = conn.execute(
        "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = ?3,
             blocked_detail = CASE WHEN status = 'blocked' THEN COALESCE(blocked_detail, ?2) ELSE blocked_detail END
         WHERE id = ?1 AND merge_queue_state = 'resolving_conflicts'",
        params![id, human, detail],
    )? > 0;
    if changed {
        forget_confirmed_for_intents(conn, id, "active")?;
        if let Some(request) = standing_request {
            forget_confirmed_request(conn, &request)?;
        }
        let disarm_queued = conn.execute(
            "UPDATE github_merge_intents SET status = ?2 WHERE work_item_id = ?1 AND status = 'active'",
            params![id, DISARM_PENDING],
        )? > 0;
        trace_attempt_stopped(conn, id, reason, disarm_queued)?;
    } else if reason != SUPERSEDED_STALE_HEAD
        && reason != WAITING_FOR_REQUIRED_CHECKS_REASON
        && reason != HANDED_OFF_TO_REVISION_REASON
    {
        // When a conflict attempt previously handed off to a revision, `stop`
        // already cleared `merge_queue_state` to NULL with "Merge paused:
        // Conflict resolution needs a revision". Refresh that specific paused
        // detail when remediation subsequently stops (`churn_threshold_exceeded`,
        // `repeated_declared_blocker`, or a terminal failure) so the card never
        // keeps the stale "needs a revision" label after stopping.
        let handed_off_paused = format!("Merge paused: {HANDED_OFF_TO_REVISION_REASON}");
        conn.execute(
            "UPDATE tasks
                SET merge_queue_detail = ?3,
                    blocked_detail = CASE WHEN status = 'blocked' THEN COALESCE(blocked_detail, ?2) ELSE blocked_detail END
              WHERE id = ?1
                AND merge_queue_state IS NULL
                AND CASE WHEN json_valid(merge_queue_detail)
                    THEN json_extract(merge_queue_detail, '$.source') = 'conflict_resolution'
                         AND json_extract(merge_queue_detail, '$.paused_label') = ?4
                    ELSE 0 END",
            params![id, human, detail, handed_off_paused],
        )?;
    }
    Ok(changed)
}

/// Hand a completed or cleared conflict resolution back to its standing merge
/// request while readiness gates (such as AI review or required checks) settle.
/// Clears `resolving_conflicts` without writing a paused banner and links any
/// attached revision-confirmation snapshot onto `intent` so re-arming preserves it.
pub(crate) fn release_to_standing_intent(conn: &Connection, intent: &boss_protocol::MergeIntent) -> Result<bool> {
    let standing_request: Option<String> = conn
        .query_row(
            "SELECT CASE WHEN json_valid(merge_queue_detail)
                    THEN json_extract(merge_queue_detail, '$.confirmation_request_id') END
             FROM tasks WHERE id = ?1 AND pr_url = ?2 AND merge_queue_state = 'resolving_conflicts'",
            params![intent.work_item_id, intent.pr_url],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let changed = conn.execute(
        "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
         WHERE id = ?1 AND pr_url = ?2 AND merge_queue_state = 'resolving_conflicts'",
        params![intent.work_item_id, intent.pr_url],
    )? > 0;
    if changed {
        if let Some(request) = standing_request {
            link_confirmed_request_to_intent(conn, &request, &intent.id)?;
        }
        let disarm_queued = conn.execute(
            "UPDATE github_merge_intents SET status = ?2 WHERE work_item_id = ?1 AND pr_url = ?3 AND status = 'active'",
            params![intent.work_item_id, DISARM_PENDING, intent.pr_url],
        )? > 0;
        if disarm_queued {
            trace_attempt_stopped(conn, &intent.work_item_id, "Waiting for readiness", true)?;
        }
    }
    Ok(changed)
}

/// Log that the merge attempt on `id` was stopped, why, whether GitHub
/// auto-merge is about to be turned off for it, and whether the request
/// behind it still stands.
///
/// Stopping an attempt does not end the request: that record decides, once
/// the item is mergeable again, whether the merge is requested again. Logged
/// where the attempt stops so the auto-merge that is about to be turned off
/// on GitHub has a cause on record.
pub(crate) fn trace_attempt_stopped(conn: &Connection, id: &str, reason: &str, disarm_queued: bool) -> Result<()> {
    let request_standing: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND status = 'active')",
        [id],
        |row| row.get(0),
    )?;
    tracing::info!(
        work_item_id = id,
        reason,
        github_auto_merge_disarm_queued = disarm_queued,
        merge_request_standing = request_standing,
        "{}",
        if request_standing {
            "merge intent: request kept; its merge attempt was stopped"
        } else {
            "merge attempt stopped; no merge request stands behind it"
        },
    );
    Ok(())
}

/// Why the merge attempt on `id` was stopped, as the card says it: the
/// paused label [`stop`] wrote. `None` once that label has been cleared.
fn stopped_reason(conn: &Connection, id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT CASE WHEN json_valid(merge_queue_detail)
                    THEN COALESCE(json_extract(merge_queue_detail, '$.disarm_reason'),
                                  json_extract(merge_queue_detail, '$.paused_label'),
                                  json_extract(merge_queue_detail, '$.status_label')) END
             FROM tasks WHERE id = ?1
               AND CASE WHEN json_valid(merge_queue_detail)
                   THEN json_extract(merge_queue_detail, '$.source') IN ('conflict_resolution', 'ci_merge_rebase', 'ci_repair')
                   ELSE 0 END",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Drop a stopped-merge explanation once the thing it explained has ended
/// (the conflict lifted, a sign-off was given, the card moved on). Never
/// touches a live request or GitHub's own queue state.
pub(crate) fn clear_stopped(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE tasks SET merge_queue_detail = NULL
         WHERE id = ?1 AND merge_queue_state IS NULL
           AND CASE WHEN json_valid(merge_queue_detail)
               THEN json_extract(merge_queue_detail, '$.source') IN ('conflict_resolution', 'ci_merge_rebase', 'ci_repair') ELSE 0 END",
        [id],
    )? > 0)
}

/// Reason recorded when a resolution halts for a person to approve deletions.
pub(crate) const DELETION_SIGNOFF_REASON: &str = "Resolution needs approval for deleted files";

/// Clear the stop explanation because the conflict itself lifted. A pending
/// deletion sign-off is a separate cause that a lifted conflict does not end.
pub(crate) fn clear_stopped_on_conflict_lift(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE tasks SET merge_queue_detail = NULL
         WHERE id = ?1 AND merge_queue_state IS NULL
           AND CASE WHEN json_valid(merge_queue_detail)
               THEN json_extract(merge_queue_detail, '$.source') = 'conflict_resolution'
                    AND COALESCE(json_extract(merge_queue_detail, '$.paused_label'), '') != ?2
               ELSE 0 END",
        params![id, format!("Merge paused: {DELETION_SIGNOFF_REASON}")],
    )? > 0)
}

fn is_conflict_stop_detail(detail: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(detail).ok().is_some_and(|v| {
        matches!(
            v.get("source").and_then(|s| s.as_str()),
            Some("conflict_resolution" | "ci_merge_rebase" | "ci_repair")
        )
    })
}

/// A different PR binding or an explicit move out of review cancels the request.
/// An armed GitHub merge is marked [`DISARM_PENDING`] on the stored PR URL so
/// the poller still withdraws it after a rebind.
pub(crate) fn cancel(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
         WHERE id = ?1 AND CASE WHEN json_valid(merge_queue_detail)
             THEN json_extract(merge_queue_detail, '$.source') = 'conflict_resolution' ELSE 0 END",
        [id],
    )?;
    conn.execute(
        "UPDATE github_merge_intents SET status = ?2 WHERE work_item_id = ?1 AND status = 'active'",
        params![id, DISARM_PENDING],
    )?;
    forget_confirmed_revisions(conn, id)?;
    Ok(())
}

fn resolving_revision_detail(existing: Option<&str>) -> String {
    let mut detail = existing
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = detail.as_object_mut() {
        obj.remove("paused_label");
        obj.insert("source".into(), serde_json::Value::String("conflict_resolution".into()));
        obj.insert(
            "status_label".into(),
            serde_json::Value::String("Resolving conflicts…".into()),
        );
        obj.insert(
            "section_order".into(),
            serde_json::json!(boss_engine_storage_values::merge_queue_section::QUEUED_NO_POSITION_SECTION_ORDER),
        );
    }
    detail.to_string()
}

/// Scalar task fields needed to decide whether a board card belongs in the
/// Merging section through persisted queue state or an active merge intent.
#[derive(bon::Builder)]
pub(crate) struct MergingCandidate<'a> {
    pub(crate) id: &'a str,
    pub(crate) status: TaskStatus,
    pub(crate) merge_queue_state: Option<&'a str>,
    pub(crate) blocked_reason: Option<&'a str>,
    pub(crate) pr_url: Option<&'a str>,
    pub(crate) pr_mergeable_state: Option<&'a str>,
    pub(crate) has_active_merge_intent: bool,
}

/// A handed-off repair belongs to this active request only while its conflict
/// revision is queued or running and the conflict has not cleared.
/// Succeeded, failed or abandoned attempts, finished or blocked revisions,
/// and attempts from earlier requests do not count. A newer failed or
/// abandoned attempt on the same request also ends the handoff, except
/// speculative predictions and CI merge-rebase events.
pub(crate) fn has_handed_off_conflict_for_intent(conn: &Connection, candidate: &MergingCandidate<'_>) -> Result<bool> {
    let Some(pr_url) = candidate.pr_url else {
        return Ok(false);
    };
    let pr_mergeable = candidate.pr_mergeable_state == Some("mergeable");
    let conflict_blocked = candidate.blocked_reason == Some("merge_conflict");
    let has_github_conflict_eviction = conn
        .query_row(
            "SELECT COALESCE(github_dequeue_reason = 'merge_conflict', 0)
             FROM tasks WHERE id = ?1 AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = ?2)",
            params![candidate.id, pr_url],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false);
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM conflict_resolutions a
         JOIN merge_intents i ON i.work_item_id = a.work_item_id AND i.pr_url = a.pr_url AND i.status = 'active'
         JOIN tasks rt ON rt.id = a.revision_task_id
         WHERE a.work_item_id = ?1 AND a.pr_url = ?2
           AND a.revision_task_id IS NOT NULL AND a.revision_task_id != ''
           AND a.status IN ('pending', 'running')
           AND rt.deleted_at IS NULL AND rt.archived_at IS NULL AND rt.status IN ('todo', 'active')
           AND NULLIF(rt.dispatch_failed_reason, '') IS NULL AND rt.parked_at IS NULL
           AND (?3 = 0
                OR ?4 != 0
                OR a.event_source = 'trunk_queue_eviction'
                OR EXISTS(SELECT 1 FROM trunk_merge_intents ti
                          WHERE ti.work_item_id = a.work_item_id AND ti.pr_url = a.pr_url
                            AND ti.status = 'active'
                            AND ti.last_trunk_state = 'boss:superseded_by_conflict')
                OR i.last_dequeue_reason = 'merge_conflict')
           AND NOT EXISTS (SELECT 1 FROM conflict_resolutions newer
                            WHERE newer.work_item_id = a.work_item_id
                              AND newer.pr_url = a.pr_url
                              AND newer.id != a.id
                              AND newer.status IN ('failed', 'abandoned')
                              AND newer.event_source NOT IN ('speculative_predicted', ?5)
                              AND newer.deferral_end_reason IS NULL
                              AND (CAST(newer.created_at AS INTEGER) > CAST(a.created_at AS INTEGER)
                                   OR (newer.created_at = a.created_at AND newer.rowid > a.rowid)))
           AND CAST(a.created_at AS INTEGER) >= CAST(i.created_at AS INTEGER))",
        params![
            candidate.id,
            pr_url,
            i32::from(pr_mergeable && !conflict_blocked),
            i32::from(has_github_conflict_eviction),
            crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE
        ],
        |row| row.get(0),
    )?)
}

/// Whether `candidate` has no persisted `merge_queue_state` yet should project
/// into `resolving_conflicts` because it has an active merge intent with a
/// live handed-off conflict-resolution revision.
pub(crate) fn is_resolving_with_active_intent(conn: &Connection, candidate: &MergingCandidate<'_>) -> Result<bool> {
    let conflict_blocked =
        candidate.status == TaskStatus::Blocked && candidate.blocked_reason == Some("merge_conflict");
    if candidate.merge_queue_state.is_none()
        && (conflict_blocked || (candidate.status == TaskStatus::InReview && candidate.blocked_reason.is_none()))
        && candidate.has_active_merge_intent
    {
        has_handed_off_conflict_for_intent(conn, candidate)
    } else {
        Ok(false)
    }
}

/// Authoritative Merging-section membership predicate shared by card
/// projection (`project`) and selective Done-section classification.
pub(crate) fn is_in_merging_section(conn: &Connection, candidate: &MergingCandidate<'_>) -> Result<bool> {
    if super::merge_intent_board::holds_lane(&candidate.status, candidate.has_active_merge_intent)
        && super::merge_intent_board::enabled(conn)?
    {
        return Ok(true);
    }
    if candidate.status == TaskStatus::InReview && candidate.merge_queue_state.is_some() {
        return Ok(true);
    }
    let conflict_blocked =
        candidate.status == TaskStatus::Blocked && candidate.blocked_reason == Some("merge_conflict");
    if conflict_blocked && candidate.merge_queue_state == Some(RESOLVING_MERGE_CONFLICT) {
        return Ok(true);
    }
    is_resolving_with_active_intent(conn, candidate)
}

/// Keep active merge intent in Merging until it ends, including after a repair
/// pushes and checks or review restart. Conflict bookkeeping still determines
/// the current gate: once a conflict clears, stop saying resolving conflicts,
/// but show the next gate inside Merging. Persisted status and merge readiness
/// are unchanged. Disabling the kill switch restores the handoff-only rule.
pub(crate) fn project(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) {
    let hold_intent = super::merge_intent_board::enabled(conn).unwrap_or_else(|err| {
        tracing::warn!(?err, "merge intent board flag lookup failed");
        false
    });
    if hold_intent {
        super::merge_intent_board::fold_repairs(conn, tasks, chores);
    }
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        // A stopped-merge explanation only describes a card under review. A
        // card that has moved on (for example back to work) must not show it.
        if task.merge_queue_state.is_none()
            && !matches!(task.status, TaskStatus::InReview | TaskStatus::Blocked)
            && task.merge_queue_detail.as_deref().is_some_and(is_conflict_stop_detail)
        {
            task.merge_queue_detail = None;
        }
        let conflict_blocked =
            task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("merge_conflict");
        let candidate = MergingCandidate::builder()
            .id(&task.id)
            .status(task.status.clone())
            .maybe_merge_queue_state(task.merge_queue_state.as_deref())
            .maybe_blocked_reason(task.blocked_reason.as_deref())
            .maybe_pr_url(task.pr_url.as_deref())
            .maybe_pr_mergeable_state(task.pr_mergeable_state.as_deref())
            .has_active_merge_intent(
                task.merge_intent
                    .as_ref()
                    .is_some_and(|intent| intent.status == boss_protocol::MERGE_INTENT_ACTIVE),
            )
            .build();
        let resolving_with_active_intent = is_resolving_with_active_intent(conn, &candidate).unwrap_or_else(|err| {
            tracing::warn!(?err, task_id = %task.id, "merge conflict projection: lifecycle lookup failed; ignoring");
            false
        });
        if task.merge_queue_state.as_deref() == Some(RESOLVING_MERGE_CONFLICT) && conflict_blocked {
            task.status = TaskStatus::InReview;
            task.blocked_reason = None;
            task.blocked_detail = None;
        } else if resolving_with_active_intent {
            task.status = TaskStatus::InReview;
            task.blocked_reason = None;
            task.blocked_detail = None;
            task.merge_queue_state = Some(RESOLVING_MERGE_CONFLICT.to_owned());
            task.merge_queue_detail = Some(resolving_revision_detail(task.merge_queue_detail.as_deref()));
        }
        // A stopped fix must not read as resolving; the standing request is
        // what still holds the card in Merging.
        if hold_intent
            && task.merge_intent.as_ref().is_some_and(|i| i.is_active())
            && task.merge_queue_state.as_deref() == Some(RESOLVING_MERGE_CONFLICT)
            && task.merge_blocking_state.as_ref().is_some_and(|state| {
                state.popover_title.as_deref() == Some(crate::merge_blocking::HALTED_CONFLICT_FIX_TITLE)
            })
        {
            task.merge_queue_state = Some(super::merge_intent_board::REQUESTED.to_owned());
        }
        if hold_intent
            && super::merge_intent_board::holds_lane(
                &task.status,
                task.merge_intent.as_ref().is_some_and(|i| i.is_active()),
            )
        {
            task.status = TaskStatus::InReview;
            task.merge_queue_state
                .get_or_insert_with(|| super::merge_intent_board::REQUESTED.to_owned());
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record the user's merge request before releasing a deferred conflict.
    pub fn start_merge_conflict_resolution(&self, id: &str, pr_url: &str, base: &str) -> Result<bool> {
        let conn = self.connect()?;
        start(&conn, id, pr_url, base)
    }

    /// Put the card into `resolving_conflicts` and record (or replace) its
    /// standing merge request in a single transaction. If either write fails,
    /// neither takes effect.
    pub fn start_merge_conflict_resolution_with_intent(&self, id: &str, pr_url: &str, base: &str) -> Result<bool> {
        self.start_merge_conflict_resolution_with_intent_at_head(id, pr_url, base, None)
    }

    pub fn start_merge_conflict_resolution_with_intent_at_head(
        &self,
        id: &str,
        pr_url: &str,
        base: &str,
        approved_head_sha: Option<&str>,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !start(&tx, id, pr_url, base)? {
            return Ok(false);
        }
        crate::merge_intent::record_merge_intent_in_tx(&tx, id, pr_url, approved_head_sha)?;
        tx.commit()?;
        Ok(true)
    }

    /// Keep GitHub's first refusal of the merge request with the standing
    /// request, so a later stop can be diagnosed.
    pub fn note_merge_refusal(&self, id: &str, message: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE tasks SET merge_queue_detail = json_set(merge_queue_detail, '$.refusal', ?2)
             WHERE id = ?1 AND merge_queue_state = 'resolving_conflicts' AND json_valid(merge_queue_detail)",
            params![id, message],
        )? > 0)
    }

    /// Drop a stale "Merge paused" explanation once the conflict has really
    /// lifted, for retire paths that do not go through signal retirement
    /// (the mechanical ladder rungs). Returns whether a label was cleared;
    /// a clear is published as a board change.
    pub fn clear_stopped_merge_label_on_conflict_lift(&self, id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = crate::PendingEvents::new();
        let cleared = clear_stopped_on_conflict_lift(&tx, id)?;
        if cleared {
            crate::board_notifications::stage_task_board_change(&mut pending, &tx, id)?;
        }
        crate::commit_and_publish(tx, pending, self.event_bus())?;
        Ok(cleared)
    }

    /// Why the merge attempt on `id` was stopped, in the words on its card.
    /// `None` when no stopped-merge explanation is on the card any more.
    pub fn merge_stopped_reason(&self, id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        stopped_reason(&conn, id)
    }

    pub fn stop_merge_conflict_resolution(&self, id: &str, reason: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = stop(&tx, id, reason)?;
        tx.commit()?;
        Ok(changed)
    }

    pub fn merge_conflict_resolution_requested(&self, id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_url = ?2
             AND deleted_at IS NULL AND merge_queue_state = 'resolving_conflicts'
             AND (status = 'in_review' OR (status = 'blocked' AND blocked_reason IN ('merge_conflict', 'ci_failure', 'ci_failure_exhausted'))))",
            params![id, pr_url],
            |row| row.get(0),
        )?)
    }

    /// Whether the request is ready to continue: the card is back in review
    /// (the resolver has released the conflict block), not merely requested.
    pub fn merge_conflict_resolution_ready(&self, id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_url = ?2 AND status = 'in_review'
             AND deleted_at IS NULL AND merge_queue_state = 'resolving_conflicts')",
            params![id, pr_url],
            |row| row.get(0),
        )?)
    }

    /// Persist the open revisions the person confirmed, before GitHub is
    /// called, so the continuation can compare against that snapshot. Returns
    /// the id of the request the snapshot belongs to.
    pub fn remember_confirmed_merge_revisions(
        &self,
        id: &str,
        pr_url: &str,
        revisions: &[OpenMergeRevision],
    ) -> Result<String> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let request_id = remember_confirmed_merge_revisions_in_tx(&tx, id, pr_url, revisions)?;
        tx.commit()?;
        Ok(request_id)
    }

    /// Drop one request's confirmation snapshot: that request was refused
    /// before GitHub accepted it. Another request's snapshot is untouched.
    pub fn forget_confirmed_merge_revisions(&self, request_id: &str) -> Result<()> {
        let conn = self.connect()?;
        forget_confirmed_request(&conn, request_id)
    }

    /// GitHub refused a request but its conflict was released into a standing
    /// request: that request now owns the confirmation snapshot. Returns
    /// whether the standing request took it over.
    pub fn attach_confirmed_merge_revisions(&self, id: &str, pr_url: &str, request_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_confirmed_revisions
             WHERE request_id = ?1 AND work_item_id = ?2 AND pr_url = ?3)",
            params![request_id, id, pr_url],
            |row| row.get(0),
        )?;
        let attached = owned
            && tx.execute(
                "UPDATE tasks SET merge_queue_detail = json_set(merge_queue_detail, '$.confirmation_request_id', ?3)
                 WHERE id = ?1 AND pr_url = ?2 AND merge_queue_state = 'resolving_conflicts'
                   AND json_valid(merge_queue_detail)",
                params![id, pr_url, request_id],
            )? > 0;
        tx.commit()?;
        Ok(attached)
    }

    /// Open revisions that were not in the confirmation snapshot. A missing
    /// snapshot treats every currently open revision as unconfirmed.
    pub fn unconfirmed_merge_revisions(&self, id: &str) -> Result<Vec<OpenMergeRevision>> {
        let conn = self.connect()?;
        let snapshot = confirmed_revision_ids(&conn, id)?;
        drop(conn);
        let open = self.open_merge_revisions(id)?;
        let Some(confirmed) = snapshot else {
            return Ok(open);
        };
        Ok(open
            .into_iter()
            .filter(|revision| !confirmed.iter().any(|id| id == &revision.id))
            .collect())
    }

    /// Cards that still owe GitHub a merge withdrawal (queue or auto-merge),
    /// keyed by the intent's stored PR URL so a rebound or moved card is still
    /// disarmed.
    pub fn list_pending_merge_disarms(&self) -> Result<Vec<PendingMergeCheck>> {
        let conn = self.connect()?;
        // Deleting, archiving or finishing a card ends its merge request, so
        // those cards are withdrawn too.
        let ended_cards = crate::merge_end_withdrawal::ENABLED_SQL;
        let mut stmt = conn.prepare(&format!(
            "SELECT t.id, t.product_id, i.pr_url
             FROM github_merge_intents i
             INNER JOIN tasks t ON t.id = i.work_item_id
             WHERE i.status = ?1
               AND ((t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived'))
                 OR ((t.deleted_at IS NOT NULL OR t.status IN ('done', 'archived')) AND {ended_cards}))
             ORDER BY i.created_at ASC"
        ))?;
        let rows = stmt.query_map([DISARM_PENDING], |row| {
            Ok(PendingMergeCheck {
                work_item_id: row.get(0)?,
                product_id: row.get(1)?,
                pr_url: row.get(2)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Whether this request was stopped while a queued or automatic merge was
    /// still armed and still needs withdrawing. A newer recorded request for
    /// the same PR supersedes it: that merge is wanted, so the stale marker is
    /// dropped. A pending disarm for a different PR is left alone.
    pub fn merge_disarm_pending(&self, id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = ?3)",
            params![id, pr_url, DISARM_PENDING],
            |row| row.get(0),
        )?;
        if !pending {
            return Ok(false);
        }
        drop(conn);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = ?3)",
            params![id, pr_url, DISARM_PENDING],
            |row| row.get(0),
        )?;
        if !pending {
            tx.commit()?;
            return Ok(false);
        }
        let live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active')",
            params![id, pr_url],
            |row| row.get(0),
        )?;
        if live {
            tx.execute(
                "UPDATE github_merge_intents SET status = 'cancelled'
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = ?3",
                params![id, pr_url, DISARM_PENDING],
            )?;
        }
        tx.commit()?;
        Ok(!live)
    }

    /// GitHub auto-merge was turned off; restore the paused explanation if a
    /// transient disarm error had replaced it. Returns whether the card changed.
    pub fn complete_merge_disarm(&self, id: &str, pr_url: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE github_merge_intents SET status = 'conflict_resolution_stopped'
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = ?3",
            params![id, pr_url, DISARM_PENDING],
        )?;
        let changed = restore_paused_merge_label(&tx, id)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Say on the card that the pause is not real yet: GitHub still has a
    /// queued or automatic merge because withdrawing it failed. The original
    /// paused explanation is kept so a later success can restore it. `error`
    /// is the full text (logged by the caller); the card label is truncated.
    /// Writes `disarm_error` for every pending obligation without clearing
    /// `resolving_conflicts` or other live merge-queue state.
    pub fn record_merge_disarm_failure(&self, id: &str, error: &str) -> Result<bool> {
        let conn = self.connect()?;
        let pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_merge_intents WHERE work_item_id = ?1 AND status = ?2)",
            params![id, DISARM_PENDING],
            |row| row.get(0),
        )?;
        if !pending {
            return Ok(false);
        }
        let (state, current): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT merge_queue_state, merge_queue_detail FROM tasks WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((None, None));
        let mut detail = current
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .filter(|value| value.is_object())
            .unwrap_or_else(|| serde_json::json!({}));
        if detail.get("source").and_then(|s| s.as_str()).is_none() {
            detail["source"] = serde_json::Value::String("conflict_resolution".into());
        }
        let paused = detail
            .get("paused_label")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| {
                let label = detail.get("status_label").and_then(|v| v.as_str())?;
                if is_disarm_failure_label(label) {
                    None
                } else {
                    Some(label.to_owned())
                }
            });
        if let Some(paused) = paused {
            detail["paused_label"] = serde_json::Value::String(paused);
        }
        if state.as_deref() != Some(RESOLVING_MERGE_CONFLICT) {
            detail["status_label"] = serde_json::Value::String(format!(
                "Merge not paused: couldn't withdraw the merge on GitHub ({})",
                truncate_disarm_error(error)
            ));
        }
        detail["disarm_error"] = serde_json::Value::String(error.to_owned());
        let detail = detail.to_string();
        Ok(conn.execute(
            "UPDATE tasks SET merge_queue_detail = ?2
             WHERE id = ?1 AND COALESCE(merge_queue_detail, '') != ?2",
            params![id, detail],
        )? > 0)
    }

    /// Remember that a pending withdrawal saw no queue or auto-merge yet, so
    /// a later empty observation can complete it. Returns whether this was
    /// the first empty observation.
    pub fn note_merge_disarm_empty_probe(&self, id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let current: Option<String> = conn
            .query_row("SELECT merge_queue_detail FROM tasks WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        let mut detail = current
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .filter(|value| value.is_object())
            .unwrap_or_else(|| serde_json::json!({}));
        if detail.get("disarm_empty_probe").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(false);
        }
        if detail.get("source").and_then(|s| s.as_str()).is_none() {
            detail["source"] = serde_json::Value::String("conflict_resolution".into());
        }
        detail["disarm_empty_probe"] = serde_json::Value::Bool(true);
        conn.execute(
            "UPDATE tasks SET merge_queue_detail = ?2 WHERE id = ?1",
            params![id, detail.to_string()],
        )?;
        Ok(true)
    }

    /// The PR reached a terminal state (`merged` or `closed`) before the
    /// disarm landed, so there is no queued or automatic merge left to
    /// withdraw. Ends the obligation and clears a stale withdrawal-failure
    /// label. Returns whether a pending disarm was retired.
    pub fn retire_pending_merge_disarm(&self, id: &str, pr_url: &str, status: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let retired = tx.execute(
            "UPDATE github_merge_intents SET status = ?3
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = ?4",
            params![id, pr_url, status, DISARM_PENDING],
        )? > 0;
        if retired {
            forget_confirmed_revisions(&tx, id)?;
            // The pause never took effect: GitHub finished the PR first. The
            // paused explanation (and a "couldn't turn off" one) would now be
            // false, so replace it with what happened.
            if status == "merged" {
                tx.execute(
                    "UPDATE tasks SET merge_queue_detail = ?2
                     WHERE id = ?1 AND merge_queue_state IS NULL
                       AND CASE WHEN json_valid(merge_queue_detail)
                           THEN json_extract(merge_queue_detail, '$.source') IN ('conflict_resolution', 'ci_merge_rebase', 'ci_repair') ELSE 0 END",
                    params![
                        id,
                        serde_json::json!({
                            "source": "conflict_resolution",
                            "status_label": MERGED_BEFORE_DISARM_LABEL,
                        })
                        .to_string()
                    ],
                )?;
            } else {
                clear_stopped(&tx, id)?;
            }
        }
        tx.commit()?;
        Ok(retired)
    }

    /// A newer merge request was recorded while its predecessor's disarm was
    /// running, and turning GitHub auto-merge back on for it failed. GitHub
    /// has nothing armed, so the card must not keep saying the merge is
    /// queued: the request is retired (`rearm_failed`) and the card says why.
    ///
    /// `intent_id` is the exact request that was being re-armed, captured
    /// before the attempt. If it is no longer the active request (it ended
    /// meanwhile and a newer one may now stand), nothing is retired.
    pub fn record_merge_rearm_failure(&self, id: &str, pr_url: &str, intent_id: &str, error: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let retired = tx.execute(
            "UPDATE github_merge_intents SET status = ?4
             WHERE id = ?3 AND work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
            params![id, pr_url, intent_id, REARM_FAILED],
        )? > 0;
        if !retired {
            tx.commit()?;
            return Ok(false);
        }
        let detail = serde_json::json!({
            "source": "conflict_resolution",
            "status_label": format!(
                "Merge not queued: couldn't turn auto-merge back on after the earlier request was stopped ({})",
                truncate_disarm_error(error)
            ),
            "rearm_error": error,
        });
        tx.execute(
            "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = ?2
             WHERE id = ?1 AND deleted_at IS NULL",
            params![id, detail.to_string()],
        )?;
        forget_confirmed_for_intent(&tx, intent_id)?;
        tx.commit()?;
        Ok(true)
    }

    /// A GitHub merge succeeded but could not be recorded: keep a durable
    /// disarm obligation for this PR until auto-merge is turned off.
    ///
    /// `prior_intent` is the active request the continuation started from
    /// (captured before it called GitHub). A different active request for
    /// this PR is a newer one the person made meanwhile: it owns GitHub's
    /// armed state and is left alone.
    pub fn record_unrecorded_merge_disarm(
        &self,
        id: &str,
        pr_url: &str,
        head_sha: &str,
        prior_intent: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let active: Option<String> = tx
            .query_row(
                "SELECT id FROM github_merge_intents
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
                params![id, pr_url],
                |row| row.get(0),
            )
            .optional()?;
        match active {
            Some(active) if Some(active.as_str()) == prior_intent => {
                tx.execute(
                    "UPDATE github_merge_intents SET status = ?2 WHERE id = ?1",
                    params![active, DISARM_PENDING],
                )?;
            }
            Some(_) => {
                tx.commit()?;
                return Ok(());
            }
            None => {}
        }
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = ?3)",
            params![id, pr_url, DISARM_PENDING],
            |row| row.get(0),
        )?;
        if !pending {
            tx.execute(
                "INSERT INTO github_merge_intents (id, work_item_id, pr_url, head_sha, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![next_id("gmi"), id, pr_url, head_sha, DISARM_PENDING, now_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace the old, pre-rebase head with the head GitHub accepted. The
    /// transaction never exposes a gap in the card's Merging state.
    pub fn finish_merge_conflict_resolution(&self, id: &str, pr_url: &str, head: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_url = ?2 AND status = 'in_review'
             AND deleted_at IS NULL AND merge_queue_state = 'resolving_conflicts')",
            params![id, pr_url],
            |row| row.get(0),
        )?;
        if !current {
            return Ok(false);
        }
        // The request continues on the new head, so its confirmation follows.
        let standing_request: Option<String> = tx
            .query_row(
                "SELECT CASE WHEN json_valid(merge_queue_detail)
                        THEN json_extract(merge_queue_detail, '$.confirmation_request_id') END
                 FROM tasks WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let prior_intents: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT id FROM github_merge_intents WHERE work_item_id = ?1 AND status = 'active'")?;
            let rows = stmt.query_map([id], |row| row.get(0))?;
            collect_rows(rows)?
        };
        tx.execute(
            "UPDATE github_merge_intents SET status = 'head_advanced' WHERE work_item_id = ?1 AND status = 'active'",
            [id],
        )?;
        crate::github_merge_intents::record_github_merge_intent_in_tx(
            &tx,
            &GithubMergeIntentInsertInput::builder()
                .work_item_id(id)
                .pr_url(pr_url)
                .head_sha(head)
                .build(),
            &boss_engine_storage_values::merge_queue_section::queued_no_position_detail(),
        )?;
        let new_intent = crate::github_merge_intents::query_active_github_merge_intent(&tx, id)?;
        if let Some(new_intent) = new_intent {
            for prior in &prior_intents {
                tx.execute(
                    "UPDATE merge_confirmed_revisions SET intent_id = ?2 WHERE intent_id = ?1",
                    params![prior, new_intent.id],
                )?;
            }
            if let Some(request) = standing_request {
                tx.execute(
                    "UPDATE merge_confirmed_revisions SET intent_id = ?2 WHERE request_id = ?1",
                    params![request, new_intent.id],
                )?;
            }
        }
        tx.execute(
            "UPDATE tasks SET blocked_detail = NULL WHERE id = ?1 AND pr_url = ?2",
            params![id, pr_url],
        )?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use boss_engine_board_gesture::BoardRow;
    use boss_protocol::{BoardGroup, ReviewSection};

    const PR: &str = "https://github.com/example/repo/pull/42";

    pub(crate) fn fixture(requested: bool) -> (WorkDb, String, String, String) {
        let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Merging");
        let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Resolve and merge");
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        if requested {
            db.record_github_merge_intent(
                GithubMergeIntentInsertInput::builder()
                    .work_item_id(&task.id)
                    .pr_url(PR)
                    .head_sha("old-head")
                    .build(),
                "{}",
            )
            .unwrap();
        }
        db.mark_chore_blocked_merge_conflict(&task.id, PR).unwrap();
        let attempt = db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&product.id)
                    .work_item_id(&task.id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base")
                    .head_sha_before("old-head")
                    .build(),
            )
            .unwrap()
            .unwrap();
        (db, product.id, task.id, attempt.id)
    }

    pub(crate) fn card(db: &WorkDb, product: &str, id: &str) -> Task {
        db.get_work_tree(product)
            .unwrap()
            .chores
            .into_iter()
            .find(|task| task.id == id)
            .unwrap()
    }

    #[test]
    fn requested_merge_stays_visible_through_resolution_and_polling() {
        let (db, product, id, attempt) = fixture(true);
        for state in [None, Some("auto_merge_enabled")] {
            let outcome = db
                .update_task_pr_poll_state(
                    &id,
                    PrPollStateInput {
                        caller: "merge_conflict_test",
                        ci_required_state: "success",
                        review_required_state: "approved",
                        ci_required_detail: None,
                        review_required_detail: None,
                        merge_queue_state: state,
                        merge_queue_detail: None,
                        preserve_merge_queue_state: false,
                        pr_mergeable_state: "conflicting",
                        pr_merge_state_status: None,
                        pr_head_sha: Some("old-head"),
                        pr_updated_at: None,
                    },
                )
                .unwrap();
            // The caller logs lane changes from this: a preserved lane must
            // not read as a move to whatever GitHub's probe reported.
            assert_eq!(
                outcome.prior_merge_queue_state.as_deref(),
                Some(RESOLVING_MERGE_CONFLICT)
            );
            assert_eq!(outcome.merge_queue_state.as_deref(), Some(RESOLVING_MERGE_CONFLICT));
            let task = card(&db, &product, &id);
            assert_eq!(task.status, TaskStatus::InReview);
            assert_eq!(task.review_section, None);
            let WorkItem::Chore(single) = db.get_work_item(&id).unwrap() else {
                panic!("expected chore")
            };
            assert_eq!(single.status, task.status);
            assert_eq!(single.blocked_reason, task.blocked_reason);
            assert!(
                task.merge_queue_detail
                    .as_deref()
                    .unwrap()
                    .contains("Resolving conflicts with main")
            );
            assert_eq!(
                BoardRow {
                    status: task.status.clone(),
                    autostart: task.autostart,
                    deferred: task.deferred,
                    blocked_reason: task.blocked_reason,
                    merge_queue_state: task.merge_queue_state,
                    has_open_question: task.operator_question.is_some(),
                    merge_request_withdrawable: false,
                }
                .position()
                .group,
                Some(BoardGroup::Merging)
            );
            // Resolver bookkeeping remains truthful; only board presentation is projected.
            assert_eq!(db.task_blocked_reason(&id).unwrap().as_deref(), Some("merge_conflict"));
        }
        db.clear_chore_blocked_merge_conflict(&id, PR).unwrap();
        db.mark_conflict_resolution_succeeded_at_rung(&attempt, Some("new-head"), 1)
            .unwrap();
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some(RESOLVING_MERGE_CONFLICT)
        );
        db.finish_merge_conflict_resolution(&id, PR, "new-head").unwrap();
        assert_eq!(card(&db, &product, &id).merge_queue_state.as_deref(), Some("queued"));
        assert_eq!(
            db.get_active_github_merge_intent(&id, PR).unwrap().unwrap().head_sha,
            "new-head"
        );
    }

    #[test]
    fn failures_and_revision_handoffs_leave_merging_with_a_reason() {
        for outcome in ["failed", "abandoned", "revision"] {
            let (db, product, id, attempt) = fixture(true);
            match outcome {
                "failed" => {
                    db.mark_conflict_resolution_failed(&attempt, "Rebase failed").unwrap();
                }
                "abandoned" => {
                    db.mark_conflict_resolution_abandoned(&attempt, "Resolution stopped")
                        .unwrap();
                }
                _ => {
                    db.set_conflict_resolution_revision_task_id(&attempt, "revision")
                        .unwrap();
                }
            }
            let task = card(&db, &product, &id);
            assert_eq!(task.merge_queue_state, None, "{outcome}");
            assert_eq!(task.review_section, Some(ReviewSection::Blocked));
            assert!(task.blocked_detail.is_some());
            assert!(db.get_active_github_merge_intent(&id, PR).unwrap().is_none());
            db.update_task_pr_poll_state(
                &id,
                PrPollStateInput {
                    caller: "merge_conflict_test",
                    merge_queue_state: Some("auto_merge_enabled"),
                    ci_required_state: "success",
                    pr_mergeable_state: "mergeable",
                    ..Default::default()
                },
            )
            .unwrap();
            let polled = card(&db, &product, &id);
            assert_eq!(polled.merge_queue_state, None);
            assert_eq!(
                polled.merge_queue_detail, task.merge_queue_detail,
                "the failure explanation must survive polling"
            );
        }
    }

    #[test]
    fn background_resolution_does_not_become_a_merge_request() {
        let (db, product, id, _) = fixture(false);
        let task = card(&db, &product, &id);
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(task.merge_queue_state, None);
        assert!(!db.merge_conflict_resolution_requested(&id, PR).unwrap());
    }

    #[test]
    fn human_moves_and_pr_rebinding_override_the_merge_request() {
        let (db, product, id, _) = fixture(true);
        db.update_work_item(
            &id,
            WorkItemPatch {
                status: Some("active".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(card(&db, &product, &id).status, TaskStatus::Active);
        assert!(!db.merge_conflict_resolution_requested(&id, PR).unwrap());
        db.update_work_item(
            &id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            !db.merge_conflict_resolution_requested(&id, PR).unwrap(),
            "returning to review cannot resurrect a cancelled merge"
        );
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        let replacement = "https://github.com/example/repo/pull/43";
        db.update_work_item(
            &id,
            WorkItemPatch {
                pr_url: Some(replacement.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!db.merge_conflict_resolution_requested(&id, replacement).unwrap());
        assert_eq!(card(&db, &product, &id).merge_queue_state, None);
    }

    #[test]
    fn changing_the_blocked_reason_cancels_the_merge_continuation() {
        let (db, product, id, _) = fixture(true);
        db.update_work_item(
            &id,
            WorkItemPatch {
                blocked_reason: Some("dependency".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(card(&db, &product, &id).merge_queue_state, None);
        assert!(!db.merge_conflict_resolution_requested(&id, PR).unwrap());
    }

    #[test]
    fn a_clean_probe_waits_for_an_in_flight_mechanical_rung() {
        let (db, product, id, attempt) = fixture(true);
        db.stamp_conflict_resolution_mechanical_rung(&attempt, 1, "lease", "ws")
            .unwrap();
        db.clear_resolved_pr_signal(&id, PR, false).unwrap();
        let live = db.get_conflict_resolution(&attempt).unwrap().unwrap();
        assert_eq!(live.status, "pending", "the resolver owns completion");
        assert_eq!(db.task_blocked_reason(&id).unwrap().as_deref(), Some("merge_conflict"));
        assert!(db.active_conflict_resolution_for_work_item(&id).unwrap().is_some());
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some(RESOLVING_MERGE_CONFLICT)
        );
        assert!(!db.merge_conflict_resolution_ready(&id, PR).unwrap());
        // Once the rung concludes, a clean probe may retire it as before.
        db.clear_conflict_resolution_mechanical_rung(&attempt).unwrap();
        db.clear_resolved_pr_signal(&id, PR, false).unwrap();
        assert!(db.active_conflict_resolution_for_work_item(&id).unwrap().is_none());
        assert!(db.merge_conflict_resolution_ready(&id, PR).unwrap());
    }

    #[test]
    fn a_stale_head_supersede_keeps_the_merge_request_but_other_abandons_stop_it() {
        let (db, product, id, attempt) = fixture(true);
        db.mark_conflict_resolution_abandoned(&attempt, "superseded_stale_head")
            .unwrap();
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some(RESOLVING_MERGE_CONFLICT)
        );
        assert!(db.get_active_github_merge_intent(&id, PR).unwrap().is_some());
        let fresh = db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&product)
                    .work_item_id(&id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base-2")
                    .head_sha_before("old-head")
                    .build(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some(RESOLVING_MERGE_CONFLICT)
        );
        db.mark_conflict_resolution_abandoned(&fresh.id, "manual_abandon")
            .unwrap();
        let task = card(&db, &product, &id);
        assert_eq!(task.merge_queue_state, None);
        let label = task.merge_queue_detail.unwrap();
        assert!(label.contains("stopped manually"), "{label}");
        assert!(!label.contains("manual_abandon"), "{label}");
    }

    fn add_open_revision(db: &WorkDb, product: &str, parent: &str, created_at: &str) -> String {
        let revision = crate::test_support::create_test_chore_manual(db, product.to_owned(), "Revision");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active', created_at = ?3 WHERE id = ?1",
                params![revision.id, parent, created_at],
            )
            .unwrap();
        revision.id
    }

    fn poll_state(db: &WorkDb, id: &str, state: Option<&str>) {
        db.update_task_pr_poll_state(
            id,
            PrPollStateInput {
                caller: "merge_conflict_test",
                merge_queue_state: state,
                ci_required_state: "success",
                pr_mergeable_state: "mergeable",
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn only_revisions_outside_the_confirmation_snapshot_stop_the_continuation() {
        let (db, product, id, _) = fixture(true);
        let confirmed = add_open_revision(&db, &product, &id, "1");
        let request = db
            .remember_confirmed_merge_revisions(
                &id,
                PR,
                &[OpenMergeRevision {
                    id: confirmed.clone(),
                    label: "r1".into(),
                    status: "active".into(),
                    status_label: "doing".into(),
                }],
            )
            .unwrap();
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(db.attach_confirmed_merge_revisions(&id, PR, &request).unwrap());
        assert!(db.unconfirmed_merge_revisions(&id).unwrap().is_empty());
        let newer = add_open_revision(&db, &product, &id, "99999999999");
        let open = db.unconfirmed_merge_revisions(&id).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, newer);
        assert_ne!(open[0].id, confirmed);
    }

    fn confirmed_open_revision(db: &WorkDb, product: &str, id: &str) -> (String, String) {
        let confirmed = add_open_revision(db, product, id, "1");
        let request = db
            .remember_confirmed_merge_revisions(
                id,
                PR,
                &[OpenMergeRevision {
                    id: confirmed.clone(),
                    label: "r1".into(),
                    status: "active".into(),
                    status_label: "doing".into(),
                }],
            )
            .unwrap();
        (confirmed, request)
    }

    fn accept_request(db: &WorkDb, id: &str, head: &str, request: &str) {
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(id)
                .pr_url(PR)
                .head_sha(head)
                .confirmation_request_id(request)
                .build(),
            "{}",
        )
        .unwrap();
    }

    #[test]
    fn a_conflict_revision_disarms_the_attempt_and_keeps_the_confirmed_request() {
        let (db, product, id, attempt) = fixture(true);
        let (_, request) = confirmed_open_revision(&db, &product, &id);
        accept_request(&db, &id, "old-head", &request);
        let standing = db.record_merge_intent(&id, PR, Some("old-head")).unwrap();
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(db.unconfirmed_merge_revisions(&id).unwrap().is_empty());

        db.set_conflict_resolution_revision_task_id(&attempt, "revision")
            .unwrap();

        assert!(db.merge_disarm_pending(&id, PR).unwrap());
        assert_eq!(db.active_merge_intent(&id, PR).unwrap().unwrap().id, standing.id);
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some(RESOLVING_MERGE_CONFLICT)
        );
        assert!(db.unconfirmed_merge_revisions(&id).unwrap().is_empty());
        assert_eq!(
            db.merge_stopped_reason(&id).unwrap().as_deref(),
            Some("Conflict resolution needs a revision")
        );

        db.complete_merge_disarm(&id, PR).unwrap();

        assert!(!db.merge_disarm_pending(&id, PR).unwrap());
        assert!(db.unconfirmed_merge_revisions(&id).unwrap().is_empty());
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some(RESOLVING_MERGE_CONFLICT)
        );

        assert!(matches!(
            db.record_merge_intent_rearm(&standing.id, "repaired").unwrap(),
            crate::MergeIntentRearm::Recorded { automatic_merges: 1 }
        ));
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(
            db.unconfirmed_merge_revisions(&id).unwrap().is_empty(),
            "the confirmation follows the rearmed submission into another conflict"
        );
        assert!(
            db.end_merge_intent(
                &standing.id,
                &crate::MergeIntentEnd {
                    status: boss_protocol::MERGE_INTENT_LAPSED,
                    reason: boss_protocol::MERGE_INTENT_REASON_ATTEMPT_ENDED,
                    detail: Some("The request ended".into()),
                    decided_head_sha: None,
                },
            )
            .unwrap()
        );
        assert!(!db.merge_conflict_resolution_requested(&id, PR).unwrap());
        assert!(db.merge_disarm_pending(&id, PR).unwrap());
    }

    #[test]
    fn a_confirmation_does_not_carry_over_to_a_rebound_pr() {
        let (db, product, id, _) = fixture(true);
        let (confirmed, _) = confirmed_open_revision(&db, &product, &id);
        let other = "https://github.com/example/repo/pull/43";
        db.update_work_item(
            &id,
            WorkItemPatch {
                pr_url: Some(other.into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(db.start_merge_conflict_resolution(&id, other, "main").unwrap());
        let open = db.unconfirmed_merge_revisions(&id).unwrap();
        assert_eq!(
            open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![confirmed.as_str()]
        );
    }

    #[test]
    fn a_cancelled_request_confirmation_does_not_cover_a_later_armed_merge() {
        let (db, product, id, _) = fixture(true);
        let (confirmed, request) = confirmed_open_revision(&db, &product, &id);
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(db.attach_confirmed_merge_revisions(&id, PR, &request).unwrap());
        assert!(db.unconfirmed_merge_revisions(&id).unwrap().is_empty());
        cancel(&db.connect().unwrap(), &id).unwrap();
        // Armed again directly on GitHub: nothing was confirmed for it.
        assert!(db.start_merge_conflict_resolution(&id, PR, "main").unwrap());
        let open = db.unconfirmed_merge_revisions(&id).unwrap();
        assert_eq!(
            open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![confirmed.as_str()]
        );
    }

    #[test]
    fn a_refused_request_confirmation_is_dropped() {
        let (db, product, id, _) = fixture(true);
        let (confirmed, request) = confirmed_open_revision(&db, &product, &id);
        db.forget_confirmed_merge_revisions(&request).unwrap();
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(!db.attach_confirmed_merge_revisions(&id, PR, &request).unwrap());
        let open = db.unconfirmed_merge_revisions(&id).unwrap();
        assert_eq!(
            open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![confirmed.as_str()]
        );
    }

    #[test]
    fn an_earlier_request_failing_keeps_the_newer_requests_confirmation() {
        let (db, product, id, _) = fixture(false);
        let (confirmed_a, request_a) = confirmed_open_revision(&db, &product, &id);
        let confirmed_b = add_open_revision(&db, &product, &id, "2");
        let request_b = db
            .remember_confirmed_merge_revisions(
                &id,
                PR,
                &[
                    OpenMergeRevision {
                        id: confirmed_a,
                        label: "r1".into(),
                        status: "active".into(),
                        status_label: "doing".into(),
                    },
                    OpenMergeRevision {
                        id: confirmed_b,
                        label: "r2".into(),
                        status: "active".into(),
                        status_label: "doing".into(),
                    },
                ],
            )
            .unwrap();
        accept_request(&db, &id, "head-b", &request_b);
        // Request A, still in flight, is refused afterwards.
        db.forget_confirmed_merge_revisions(&request_a).unwrap();
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(
            db.unconfirmed_merge_revisions(&id).unwrap().is_empty(),
            "request B's confirmation survives request A's refusal"
        );
    }

    #[test]
    fn a_refusal_before_github_leaves_nothing_for_a_later_github_armed_merge() {
        let (db, product, id, _) = fixture(false);
        let (confirmed, _refused_request) = confirmed_open_revision(&db, &product, &id);
        // The request was refused before GitHub accepted it and nothing
        // dropped its snapshot. The same PR is then armed directly on GitHub.
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&id)
                .pr_url(PR)
                .head_sha("armed-on-github")
                .build(),
            "{}",
        )
        .unwrap();
        assert!(db.start_merge_conflict_resolution(&id, PR, "main").unwrap());
        let open = db.unconfirmed_merge_revisions(&id).unwrap();
        assert_eq!(
            open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![confirmed.as_str()]
        );
    }

    #[test]
    fn a_head_advance_during_resolution_keeps_the_standing_requests_confirmation() {
        let (db, product, id, _) = fixture(false);
        let (_, request) = confirmed_open_revision(&db, &product, &id);
        accept_request(&db, &id, "old-head", &request);
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(db.retire_github_merge_intent(&id, PR, "head_advanced").unwrap());
        assert!(db.unconfirmed_merge_revisions(&id).unwrap().is_empty());
    }

    #[test]
    fn a_pending_disarm_is_retired_once_the_pr_finishes() {
        let (db, _, id, _) = fixture(true);
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        assert!(db.stop_merge_conflict_resolution(&id, "manual_abandon").unwrap());
        assert_eq!(db.list_pending_merge_disarms().unwrap().len(), 1);
        assert!(db.retire_pending_merge_disarm(&id, PR, "merged").unwrap());
        assert!(db.list_pending_merge_disarms().unwrap().is_empty());
        assert!(!db.merge_disarm_pending(&id, PR).unwrap());
    }

    #[test]
    fn a_merged_pr_does_not_keep_a_paused_label_and_a_closed_one_drops_it() {
        for (status, expected) in [("merged", Some("Merged on GitHub")), ("closed", None)] {
            let (db, product, id, _) = fixture(true);
            db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
            db.stop_merge_conflict_resolution(&id, "manual_abandon").unwrap();
            db.record_merge_disarm_failure(&id, "boom").unwrap();
            assert!(db.retire_pending_merge_disarm(&id, PR, status).unwrap());
            let detail = card(&db, &product, &id).merge_queue_detail;
            match expected {
                Some(text) => {
                    let detail = detail.unwrap();
                    assert!(detail.contains(text), "{detail}");
                    assert!(!detail.contains("paused"), "{detail}");
                    assert!(!detail.contains("couldn't turn off"), "{detail}");
                }
                None => assert_eq!(detail, None),
            }
        }
    }

    #[test]
    fn a_newer_active_request_is_not_converted_into_a_disarm() {
        let (db, _, id, _) = fixture(true);
        let prior = db.get_active_github_merge_intent(&id, PR).unwrap().unwrap().id;
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        db.stop_merge_conflict_resolution(&id, "manual_abandon").unwrap();
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&id)
                .pr_url(PR)
                .head_sha("fresh")
                .build(),
            "{}",
        )
        .unwrap();
        db.record_unrecorded_merge_disarm(&id, PR, "resolved", Some(&prior))
            .unwrap();
        assert_eq!(
            db.get_active_github_merge_intent(&id, PR).unwrap().unwrap().head_sha,
            "fresh"
        );
    }

    #[test]
    fn a_reopened_revision_is_unconfirmed_even_if_it_was_created_before_the_request() {
        let (db, product, id, _) = fixture(true);
        let closed = add_open_revision(&db, &product, &id, "1");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&closed])
            .unwrap();
        let request = db.remember_confirmed_merge_revisions(&id, PR, &[]).unwrap();
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        db.attach_confirmed_merge_revisions(&id, PR, &request).unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&closed])
            .unwrap();
        let open = db.unconfirmed_merge_revisions(&id).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, closed);
    }

    #[test]
    fn a_revision_opened_while_the_github_request_is_in_flight_is_unconfirmed() {
        let (db, product, id, _) = fixture(true);
        let request = db.remember_confirmed_merge_revisions(&id, PR, &[]).unwrap();
        let in_flight = add_open_revision(&db, &product, &id, "1");
        db.start_merge_conflict_resolution(&id, PR, "main").unwrap();
        db.attach_confirmed_merge_revisions(&id, PR, &request).unwrap();
        let open = db.unconfirmed_merge_revisions(&id).unwrap();
        assert_eq!(
            open.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![in_flight.as_str()]
        );
    }

    #[test]
    fn a_stopped_merge_is_turned_off_on_github_before_the_card_stays_paused() {
        let (db, product, id, attempt) = fixture(true);
        db.mark_conflict_resolution_failed(&attempt, "Rebase failed").unwrap();
        assert!(db.get_active_github_merge_intent(&id, PR).unwrap().is_none());
        assert!(db.merge_disarm_pending(&id, PR).unwrap(), "auto-merge is still armed");
        // While the disarm is outstanding, GitHub's armed report cannot hide the pause.
        poll_state(&db, &id, Some("auto_merge_enabled"));
        assert_eq!(card(&db, &product, &id).merge_queue_state, None);
        db.record_merge_disarm_failure(&id, "boom\nmore gh stderr").unwrap();
        let failed = card(&db, &product, &id).merge_queue_detail.unwrap();
        let failed_json: serde_json::Value = serde_json::from_str(&failed).unwrap();
        let label = failed_json["status_label"].as_str().unwrap();
        assert!(label.contains("couldn't withdraw the merge"), "{label}");
        assert!(label.contains("boom"), "{label}");
        assert!(
            !label.contains("more gh stderr"),
            "the card label truncates extra gh stderr lines: {label}"
        );
        assert_eq!(
            failed_json["disarm_error"].as_str(),
            Some("boom\nmore gh stderr"),
            "the full error stays in the detail JSON for the log"
        );
        db.complete_merge_disarm(&id, PR).unwrap();
        assert!(!db.merge_disarm_pending(&id, PR).unwrap());
        let restored = card(&db, &product, &id).merge_queue_detail.unwrap();
        assert!(restored.contains("Merge paused"), "{restored}");
        assert!(!restored.contains("couldn't withdraw the merge"), "{restored}");
        poll_state(&db, &id, None);
        let after_empty = card(&db, &product, &id).merge_queue_detail.unwrap();
        assert!(after_empty.contains("Merge paused"), "{after_empty}");
        assert!(!after_empty.contains("couldn't withdraw the merge"), "{after_empty}");
        // Once disarmed, a live GitHub report is shown as it is.
        poll_state(&db, &id, Some("auto_merge_enabled"));
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some("auto_merge_enabled")
        );
    }

    #[test]
    fn a_failed_withdrawal_is_shown_while_conflicts_are_still_resolving() {
        let (db, product, id, attempt) = fixture(true);
        db.record_merge_intent(&id, PR, Some("old-head")).unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt, "revision")
            .unwrap();
        assert_eq!(
            card(&db, &product, &id).merge_queue_state.as_deref(),
            Some(RESOLVING_MERGE_CONFLICT)
        );
        assert!(db.merge_disarm_pending(&id, PR).unwrap());
        assert!(db.record_merge_disarm_failure(&id, "boom").unwrap());
        let task = card(&db, &product, &id);
        assert_eq!(task.merge_queue_state.as_deref(), Some(RESOLVING_MERGE_CONFLICT));
        let detail: serde_json::Value = serde_json::from_str(task.merge_queue_detail.as_deref().unwrap()).unwrap();
        assert_eq!(detail["disarm_error"].as_str(), Some("boom"));
        assert!(
            detail["status_label"]
                .as_str()
                .unwrap_or("")
                .contains("Resolving conflicts"),
            "{}",
            detail
        );
    }

    #[test]
    fn a_failed_withdrawal_is_shown_after_the_stop_detail_is_cleared() {
        let (db, product, id, _) = fixture(true);
        let intent = db.record_merge_intent(&id, PR, Some("old-head")).unwrap();
        assert!(db.hold_merge_intent_after_conflict(&intent).unwrap());
        assert!(db.merge_disarm_pending(&id, PR).unwrap());
        assert_eq!(card(&db, &product, &id).merge_queue_detail, None);
        assert!(db.record_merge_disarm_failure(&id, "boom").unwrap());
        let detail = card(&db, &product, &id).merge_queue_detail.unwrap();
        assert!(detail.contains("disarm_error"), "{detail}");
        assert!(detail.contains("boom"), "{detail}");
    }

    #[test]
    fn a_ci_repair_disarm_failure_survives_a_live_queue_poll() {
        let (db, product, id, attempt) = fixture(true);
        db.mark_conflict_resolution_failed(&attempt, "Rebase failed").unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET merge_queue_detail = ?2 WHERE id = ?1",
                params![
                    id,
                    serde_json::json!({
                        "source": "ci_repair",
                        "status_label": "Merge requested: waiting for automatic CI repair",
                        "paused_label": "Merge requested: waiting for automatic CI repair"
                    })
                    .to_string()
                ],
            )
            .unwrap();
        assert!(db.merge_disarm_pending(&id, PR).unwrap());
        assert!(db.record_merge_disarm_failure(&id, "boom").unwrap());
        poll_state(&db, &id, Some("auto_merge_enabled"));
        let task = card(&db, &product, &id);
        assert_eq!(task.merge_queue_state, None);
        let detail: serde_json::Value = serde_json::from_str(task.merge_queue_detail.as_deref().unwrap()).unwrap();
        assert_eq!(detail["disarm_error"].as_str(), Some("boom"));
        assert_eq!(detail["source"].as_str(), Some("ci_repair"));
    }

    #[test]
    fn cancelling_or_rebinding_still_withdraws_the_github_merge() {
        let (db, product, id, _) = fixture(true);
        db.update_work_item(
            &id,
            WorkItemPatch {
                status: Some("active".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let pending = db.list_pending_merge_disarms().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].pr_url, PR);
        assert_eq!(pending[0].work_item_id, id);
        assert_eq!(card(&db, &product, &id).status, TaskStatus::Active);

        let (db, _, id, _) = fixture(true);
        let replacement = "https://github.com/example/repo/pull/43";
        db.update_work_item(
            &id,
            WorkItemPatch {
                pr_url: Some(replacement.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let pending = db.list_pending_merge_disarms().unwrap();
        assert_eq!(pending.len(), 1, "the old PR is still withdrawn after a rebind");
        assert_eq!(pending[0].pr_url, PR);
    }

    #[test]
    fn a_newer_merge_request_supersedes_a_pending_disarm() {
        let (db, _, id, attempt) = fixture(true);
        db.mark_conflict_resolution_failed(&attempt, "Rebase failed").unwrap();
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&id)
                .pr_url(PR)
                .head_sha("new-head")
                .build(),
            "{}",
        )
        .unwrap();
        assert!(
            !db.merge_disarm_pending(&id, PR).unwrap(),
            "the new request must stay armed"
        );
        assert!(db.get_active_github_merge_intent(&id, PR).unwrap().is_some());
    }

    #[test]
    fn a_pending_disarm_for_one_pr_survives_a_new_request_for_another() {
        let (db, _, id, attempt) = fixture(true);
        db.mark_conflict_resolution_failed(&attempt, "Rebase failed").unwrap();
        assert!(db.merge_disarm_pending(&id, PR).unwrap());
        let other = "https://github.com/example/repo/pull/43";
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&id)
                .pr_url(other)
                .head_sha("other-head")
                .build(),
            "{}",
        )
        .unwrap();
        assert!(
            db.merge_disarm_pending(&id, PR).unwrap(),
            "PR A's disarm must not be cancelled by a request for PR B"
        );
        assert!(db.get_active_github_merge_intent(&id, other).unwrap().is_some());
    }

    #[test]
    fn observed_github_auto_merge_is_disarmed_when_resolution_stops() {
        let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Observed arm");
        let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.update_task_pr_poll_state(
            &task.id,
            PrPollStateInput {
                caller: "merge_conflict_test",
                merge_queue_state: Some("auto_merge_enabled"),
                ci_required_state: "success",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("polled-head"),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(db.get_active_github_merge_intent(&task.id, PR).unwrap().is_none());
        db.mark_chore_blocked_merge_conflict(&task.id, PR).unwrap();
        assert_eq!(
            db.get_active_github_merge_intent(&task.id, PR)
                .unwrap()
                .unwrap()
                .head_sha,
            "polled-head"
        );
        let attempt = db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&product.id)
                    .work_item_id(&task.id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base")
                    .head_sha_before("polled-head")
                    .build(),
            )
            .unwrap()
            .unwrap();
        db.mark_conflict_resolution_failed(&attempt.id, "Rebase failed")
            .unwrap();
        assert!(db.merge_disarm_pending(&task.id, PR).unwrap());
    }

    #[test]
    fn the_stopped_explanation_ends_with_its_cause() {
        // A revision is handed the conflict, then the conflict lifts.
        let (db, product, id, attempt) = fixture(true);
        db.set_conflict_resolution_revision_task_id(&attempt, "revision")
            .unwrap();
        assert!(card(&db, &product, &id).merge_queue_detail.is_some());
        // Handing the conflict to the revision keeps the reason on the card.
        db.clear_chore_blocked_merge_conflict(&id, PR).unwrap();
        assert!(
            card(&db, &product, &id)
                .merge_queue_detail
                .unwrap()
                .contains("Merge paused")
        );
        // Retiring the signal once the conflict really lifts clears it.
        db.clear_resolved_pr_signal(&id, PR, false).unwrap();
        assert_eq!(card(&db, &product, &id).merge_queue_detail, None);

        // A person approves the deletion sign-off by moving the card back to review.
        let (db, product, id, _) = fixture(true);
        db.mark_chore_blocked_deletion_signoff(&id, PR).unwrap();
        let halted = card(&db, &product, &id);
        assert!(
            halted
                .merge_queue_detail
                .unwrap()
                .contains("needs approval for deleted files")
        );
        db.update_work_item(
            &id,
            WorkItemPatch {
                status: Some("in_review".into()),
                blocked_reason: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(card(&db, &product, &id).merge_queue_detail, None);
    }

    #[test]
    fn a_kept_refusal_survives_the_detail_being_rebuilt() {
        // A released request is refused by GitHub, then the conflict returns and
        // resolution is attempted and stops: the refusal must still be shown.
        let (db, _product, id, attempt) = fixture(true);
        db.mark_conflict_resolution_abandoned(&attempt, "manual_abandon")
            .unwrap();
        db.clear_chore_blocked_merge_conflict(&id, PR).unwrap();
        db.clear_merge_conflict_signal_only(&id).unwrap();
        // Release the deferred request back to a standing one.
        assert!(db.start_merge_conflict_resolution(&id, PR, "main").unwrap());
        assert!(db.note_merge_refusal(&id, "Pull request is not mergeable").unwrap());
        // A new conflict: the block must really transition now.
        assert!(
            db.mark_chore_blocked_merge_conflict(&id, PR).unwrap().is_some(),
            "the task must transition to blocked after the refusal is recorded"
        );
        let retry = db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&_product)
                    .work_item_id(&id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base2")
                    .head_sha_before("new-head")
                    .build(),
            )
            .unwrap()
            .unwrap();
        assert!(db.stop_merge_conflict_resolution(&id, "Merge failed: x").unwrap());
        let detail: String = db
            .connect()
            .unwrap()
            .query_row("SELECT merge_queue_detail FROM tasks WHERE id = ?1", [&id], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(detail.contains("Pull request is not mergeable"), "{detail}");
        assert!(!retry.id.is_empty());
    }

    #[test]
    fn a_mechanical_retire_clears_a_label_left_by_an_earlier_stop() {
        let (db, product, id, attempt) = fixture(true);
        db.mark_conflict_resolution_failed(&attempt, "Rebase failed").unwrap();
        assert!(
            card(&db, &product, &id)
                .merge_queue_detail
                .unwrap()
                .contains("Merge paused")
        );
        // A new conflict re-blocks the card, then a mechanical rung retires it
        // through the ladder's calls rather than signal retirement.
        db.clear_chore_blocked_merge_conflict(&id, PR).unwrap();
        db.mark_chore_blocked_merge_conflict(&id, PR).unwrap();
        db.clear_chore_blocked_merge_conflict(&id, PR).unwrap();
        db.clear_merge_conflict_signal_only(&id).unwrap();
        assert!(db.clear_stopped_merge_label_on_conflict_lift(&id).unwrap());
        assert_eq!(card(&db, &product, &id).merge_queue_detail, None);
    }

    #[test]
    fn a_stopped_explanation_never_shows_on_a_card_that_moved_to_work() {
        let (db, product, id, attempt) = fixture(true);
        db.mark_conflict_resolution_failed(&attempt, "Rebase failed").unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'active', blocked_reason = NULL WHERE id = ?1",
                [&id],
            )
            .unwrap();
        assert_eq!(card(&db, &product, &id).merge_queue_detail, None);
    }

    #[test]
    fn stopping_keeps_the_readable_blocked_detail_and_leaves_review_rows_alone() {
        let (db, product, id, attempt) = fixture(true);
        db.mark_conflict_resolution_abandoned(&attempt, "manual_abandon")
            .unwrap();
        let detail = card(&db, &product, &id).blocked_detail;
        assert_ne!(detail.as_deref(), Some("manual_abandon"), "{detail:?}");

        let (db, product, id, _) = fixture(true);
        db.clear_chore_blocked_merge_conflict(&id, PR).unwrap();
        assert!(
            db.stop_merge_conflict_resolution(&id, "Merge failed after conflict resolution: x")
                .unwrap()
        );
        assert_eq!(card(&db, &product, &id).blocked_detail, None);
    }

    #[test]
    fn reason_codes_become_short_prose() {
        assert_eq!(
            human_reason("revision_create_failed"),
            "couldn't start a revision to fix the conflict"
        );
        assert_eq!(
            human_reason("lockfile_regeneration_failed: cargo exploded"),
            "couldn't regenerate the lockfile"
        );
        assert_eq!(human_reason("some_new_code"), "conflict resolution didn't finish");
        assert_eq!(human_reason("Rebase failed"), "Rebase failed");
    }

    pub(crate) fn single(db: &WorkDb, id: &str) -> Task {
        match db.get_work_item(id).unwrap() {
            WorkItem::Chore(task) | WorkItem::Task(task) => task,
            _ => unreachable!(),
        }
    }

    fn is_merging(task: &Task) -> bool {
        BoardRow {
            status: task.status.clone(),
            autostart: task.autostart,
            deferred: task.deferred,
            blocked_reason: task.blocked_reason.clone(),
            merge_queue_state: task.merge_queue_state.clone(),
            has_open_question: task.operator_question.is_some(),
            merge_request_withdrawable: false,
        }
        .position()
        .group
            == Some(BoardGroup::Merging)
    }

    /// Both reads (board and single item) must agree on whether the card is Merging.
    pub(crate) fn assert_merging(db: &WorkDb, product: &str, id: &str, expected: bool, context: &str) {
        for task in [card(db, product, id), single(db, id)] {
            assert_eq!(is_merging(&task), expected, "{context}: {:?}", task.status);
            assert_eq!(task.merge_queue_state.is_some(), expected, "{context}");
        }
    }

    pub(crate) fn set_revision_status(db: &WorkDb, revision: &str, status: &str) {
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![revision, status])
            .unwrap();
    }

    /// Run the production handoff: the conflict attempt links a revision and
    /// the parent's conflict block is released for it.
    pub(crate) fn hand_off_to_revision(db: &WorkDb, id: &str, attempt: &str) -> String {
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(id)
                    .description("Resolve merge conflict")
                    .created_via(format!("{}{attempt}", boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX))
                    .build(),
                &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
            )
            .unwrap();
        db.set_conflict_resolution_revision_task_id(attempt, &revision.id)
            .unwrap();
        db.clear_chore_blocked_merge_conflict(id, PR).unwrap();
        revision.id
    }

    pub(crate) fn end_intent(db: &WorkDb, intent_id: &str) {
        assert!(
            db.end_merge_intent(
                intent_id,
                &MergeIntentEnd {
                    status: boss_protocol::MERGE_INTENT_WITHDRAWN,
                    reason: boss_protocol::MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW,
                    detail: None,
                    decided_head_sha: None,
                },
            )
            .unwrap()
        );
    }

    pub(crate) fn record_earlier_intent(db: &WorkDb, id: &str) -> boss_protocol::MergeIntent {
        let intent = db.record_merge_intent(id, PR, Some("old-head")).unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE merge_intents SET created_at = '0' WHERE id = ?1", [&intent.id])
            .unwrap();
        intent
    }

    #[test]
    fn live_merge_intent_keeps_the_card_in_merging_through_the_conflict_revision_handoff() {
        let (db, product, id, attempt) = fixture(true);
        let intent = record_earlier_intent(&db, &id);
        let revision = hand_off_to_revision(&db, &id, &attempt);

        // The real post-unblock row: in review, no blocked reason, no queue state.
        let raw = db.get_work_item(&id).unwrap();
        assert!(matches!(raw, WorkItem::Chore(_) | WorkItem::Task(_)));
        assert_eq!(db.task_blocked_reason(&id).unwrap(), None);
        for status in ["todo", "active", "blocked"] {
            set_revision_status(&db, &revision, status);
            assert_merging(&db, &product, &id, true, &format!("revision {status}"));
        }
        // The revision landed but the attempt is not retired yet: still Merging.
        set_revision_status(&db, &revision, "in_review");
        assert_merging(&db, &product, &id, true, "revision landed, attempt unretired");
        let task = card(&db, &product, &id);
        assert_eq!(task.status, TaskStatus::InReview);
        assert_eq!(task.review_section, None);
        assert!(
            task.merge_queue_detail
                .as_deref()
                .unwrap()
                .contains("Resolving conflicts")
        );

        db.clear_resolved_pr_signal(&id, PR, false).unwrap();
        assert_eq!(
            db.get_conflict_resolution(&attempt).unwrap().unwrap().status,
            "succeeded"
        );
        for status in ["in_review", "done", "archived"] {
            set_revision_status(&db, &revision, status);
            assert_merging(&db, &product, &id, true, &format!("retired attempt, revision {status}"));
            let task = card(&db, &product, &id);
            assert_eq!(
                task.merge_queue_state.as_deref(),
                Some(super::super::merge_intent_board::REQUESTED)
            );
            assert_eq!(task.merge_queue_detail, None);
            assert_eq!(task.merge_blocking_state, None);
            assert!(task.merge_intent.as_ref().is_some_and(|i| i.is_active()));
            let (WorkItem::Task(readiness) | WorkItem::Chore(readiness)) =
                db.get_work_item_for_merge_readiness(&id).unwrap()
            else {
                panic!("expected task")
            };
            assert_eq!(readiness.merge_queue_state, None);
        }

        end_intent(&db, &intent.id);
        assert_merging(&db, &product, &id, false, "intent ended");
    }

    #[test]
    fn conflict_cleared_then_head_advances_with_stale_review_leaves_resolving_conflicts() {
        let (db, product, id, attempt) = fixture(true);
        let intent = db.record_merge_intent(&id, PR, Some("d05ef9b000000")).unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE merge_intents SET created_at = '0' WHERE id = ?1", [&intent.id])
            .unwrap();
        let revision = hand_off_to_revision(&db, &id, &attempt);
        assert_merging(&db, &product, &id, true, "while conflict revision is queued");

        // Earlier head had a clean AI review.
        let review_exec = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&id)
                    .kind(boss_protocol::ExecutionKind::PrReview)
                    .status(crate::ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                [&review_exec.id],
            )
            .unwrap();
            WorkDb::insert_review_verdict_in_tx(
                &conn,
                &review_exec.id,
                &id,
                &crate::ReviewVerdictInput {
                    head_sha: Some("fe5836f000000".to_owned()),
                    findings_count: 0,
                    revision_warranted: false,
                    gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
                },
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET last_reviewed_sha = 'fe5836f000000' WHERE id = ?1",
                [&id],
            )
            .unwrap();
        }

        // Conflict clears automatically and head advances to 0873dc471; review
        // admission is deferred (review pool full).
        db.clear_resolved_pr_signal(&id, PR, false).unwrap();
        db.create_attention_item(boss_protocol::CreateAttentionItemInput {
            work_item_id: Some(id.clone()),
            kind: "pr_review_admission_deferred".to_owned(),
            title: "Review deferred".to_owned(),
            body_markdown: "Waiting for review pool slot.".to_owned(),
            execution_id: None,
            status: None,
            resolved_at: None,
        })
        .unwrap();
        db.update_task_pr_poll_state_with_raw_ci(
            &id,
            crate::PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "unknown",
                ci_required_detail: None,
                review_required_detail: None,
                merge_queue_state: None,
                merge_queue_detail: None,
                preserve_merge_queue_state: false,
                pr_mergeable_state: "mergeable",
                pr_merge_state_status: Some("CLEAN"),
                pr_head_sha: Some("0873dc4710000"),
                pr_updated_at: None,
            },
            Some("success"),
        )
        .unwrap();
        set_revision_status(&db, &revision, "archived");

        assert_merging(&db, &product, &id, true, "conflict cleared and head advanced");
        let task = card(&db, &product, &id);
        assert_eq!(
            task.merge_queue_state.as_deref(),
            Some(super::super::merge_intent_board::REQUESTED)
        );
        assert_eq!(task.merge_queue_detail, None);
        assert_eq!(task.merge_blocking_state, None);
        assert_eq!(task.ai_review_state.as_deref(), Some("not_reviewed"));
        assert_eq!(task.last_reviewed_sha.as_deref(), Some("fe5836f000000"));
        assert_eq!(task.review_section, None);
        assert!(task.merge_intent.as_ref().is_some_and(|i| i.is_active()));
    }

    #[test]
    fn merging_projection_follows_intent_independently_of_conflict_handoff() {
        // No merge intent: the stopped attempt leaves the card unprojected.
        let (db, product, id, attempt) = fixture(false);
        hand_off_to_revision(&db, &id, &attempt);
        assert_merging(&db, &product, &id, false, "no intent");

        // Intent no longer active.
        let (db, product, id, attempt) = fixture(true);
        let intent = record_earlier_intent(&db, &id);
        hand_off_to_revision(&db, &id, &attempt);
        assert_merging(&db, &product, &id, true, "baseline");
        db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_LAPSED,
                reason: boss_protocol::MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW,
                detail: None,
                decided_head_sha: None,
            },
        )
        .unwrap();
        assert_merging(&db, &product, &id, false, "intent lapsed");

        // A new standing request owns the lane even without a current handoff.
        let (db, product, id, attempt) = fixture(true);
        hand_off_to_revision(&db, &id, &attempt);
        let intent = db.record_merge_intent(&id, PR, Some("old-head")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = '9999999999' WHERE id = ?1",
                [&intent.id],
            )
            .unwrap();
        assert_merging(&db, &product, &id, true, "attempt before intent");

        // A current block is shown inside Merging during a live request.
        let (db, product, id, attempt) = fixture(true);
        record_earlier_intent(&db, &id);
        hand_off_to_revision(&db, &id, &attempt);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure', merge_queue_state = NULL WHERE id = ?1",
                [&id],
            )
            .unwrap();
        assert_merging(&db, &product, &id, true, "other blocked reason");

        // Failed attempts still show their gate inside the active request.
        for status in ["failed", "abandoned"] {
            let (db, product, id, attempt) = fixture(true);
            record_earlier_intent(&db, &id);
            hand_off_to_revision(&db, &id, &attempt);
            if status == "failed" {
                db.mark_conflict_resolution_failed(&attempt, status).unwrap();
            } else {
                db.mark_conflict_resolution_abandoned(&attempt, status).unwrap();
            }
            assert_merging(&db, &product, &id, true, status);
        }
        let (db, product, id, _) = fixture(true);
        record_earlier_intent(&db, &id);
        db.clear_chore_blocked_merge_conflict(&id, PR).unwrap();
        db.stop_merge_conflict_resolution(&id, "manual_abandon").unwrap();
        assert_merging(&db, &product, &id, false, "explicit stop ends intent");

        // An unrelated (non-conflict) open revision does not count.
        db.create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&id)
                .description("Address review feedback")
                .build(),
            &crate::FakePrStateChecker::always(crate::PrOpenState::Open),
        )
        .unwrap();
        assert_merging(&db, &product, &id, false, "unrelated revision");
    }
}
