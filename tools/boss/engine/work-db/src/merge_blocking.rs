//! Engine-derived merge-blocking state for PR cards.
//!
//! Reconciles GitHub mergeability (`pr_mergeable_state`), Trunk merge-queue
//! intents (`trunk_merge_intents`), standing merge requests (`merge_intents`),
//! and active conflict resolutions (`conflict_resolutions` / in-progress
//! revisions) into a single plain-language `MergeBlockingState` on `Task`.
//! Clients render it directly without re-deriving from raw engine states.

use std::collections::{HashMap, HashSet};

use boss_protocol::{
    MERGE_BLOCKING_KIND_CONFLICT, MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_QUEUE_REJECTED,
    MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT,
    MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_ACTIVE, MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED,
    MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MergeBlockingState, Task, TaskKind,
};
use rusqlite::{Connection, params_from_iter};

use crate::merge_conflict_merging::RESOLVING_MERGE_CONFLICT;
use crate::schema_init::{table_exists, table_has_column};
use crate::trunk_merge_intents::{TRUNK_INTENT_SUBMIT_FAILED, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT};
use crate::{Result, collect_rows};

pub(crate) const MIGRATION_ID: &str = "20261202_1800_merge_blocking_board_journal";
pub(crate) const QUEUE_DEPARTURES_MIGRATION_ID: &str = "20261202_2200_github_queue_departures";

/// GitHub merge-queue dequeue cause stored independently of a Boss merge request.
const GITHUB_DEQUEUE_FAILED_CHECKS: &str = "failed_checks";
const GITHUB_DEQUEUE_MERGE_CONFLICT: &str = "merge_conflict";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if table_exists(conn, "merge_intents")? && !table_has_column(conn, "merge_intents", "last_dequeue_reason")? {
        conn.execute_batch("ALTER TABLE merge_intents ADD COLUMN last_dequeue_reason TEXT")?;
    }
    install_journal_triggers(conn)
}

/// Observed GitHub dequeue cause stored on the task row so it survives
/// without a Boss merge request. A later enqueue, submission, or merge
/// clears the columns. Columns on `tasks` reuse that table's board journal.
pub(super) fn migrate_github_queue_departures(conn: &Connection) -> Result<()> {
    if table_exists(conn, "tasks")? && !table_has_column(conn, "tasks", "github_dequeue_reason")? {
        conn.execute_batch(
            "ALTER TABLE tasks ADD COLUMN github_dequeue_reason TEXT;
             ALTER TABLE tasks ADD COLUMN github_dequeue_pr_url TEXT;
             ALTER TABLE tasks ADD COLUMN github_dequeue_at INTEGER;",
        )?;
    }
    if table_has_column(conn, "tasks", "github_dequeue_reason")?
        && table_exists(conn, "merge_intents")?
        && table_has_column(conn, "merge_intents", "last_dequeue_reason")?
    {
        conn.execute_batch(
            "UPDATE tasks
             SET github_dequeue_reason = (
                    SELECT lower(last_dequeue_reason) FROM merge_intents
                    WHERE work_item_id = tasks.id AND status = 'active'
                      AND last_dequeue_reason IS NOT NULL
                    LIMIT 1
                 ),
                 github_dequeue_pr_url = (
                    SELECT pr_url FROM merge_intents
                    WHERE work_item_id = tasks.id AND status = 'active'
                      AND last_dequeue_reason IS NOT NULL
                    LIMIT 1
                 ),
                 github_dequeue_at = (
                    SELECT COALESCE(last_dequeue_at, 0) FROM merge_intents
                    WHERE work_item_id = tasks.id AND status = 'active'
                      AND last_dequeue_reason IS NOT NULL
                    LIMIT 1
                 )
             WHERE github_dequeue_reason IS NULL
               AND EXISTS (
                    SELECT 1 FROM merge_intents
                    WHERE work_item_id = tasks.id AND status = 'active'
                      AND last_dequeue_reason IS NOT NULL
               )",
        )?;
    }
    Ok(())
}

/// Record a GitHub merge-queue departure for this PR. Newer events replace
/// older ones; an older replay is ignored.
pub(crate) fn persist_github_queue_departure(
    tx: &Connection,
    work_item_id: &str,
    pr_url: &str,
    queue_reason: &str,
    event_created_at: i64,
    head_sha: Option<&str>,
) -> Result<bool> {
    if !table_has_column(tx, "tasks", "github_dequeue_reason")? {
        return Ok(false);
    }
    let reason = queue_reason.to_ascii_lowercase();
    let changed = tx.execute(
        "UPDATE tasks
         SET github_dequeue_reason = ?2,
             github_dequeue_pr_url = ?3,
             github_dequeue_at = ?4,
             github_dequeue_head_sha = ?5
         WHERE id = ?1
           AND (github_dequeue_at IS NULL OR github_dequeue_at < ?4
                OR (github_dequeue_at = ?4 AND github_dequeue_head_sha IS NULL))",
        rusqlite::params![work_item_id, reason, pr_url, event_created_at, head_sha],
    )?;
    Ok(changed > 0)
}

/// Drop a stored GitHub dequeue once the PR is resubmitted or merged.
pub(crate) fn clear_github_queue_departure(tx: &Connection, work_item_id: &str, pr_url: &str) -> Result<()> {
    if !table_has_column(tx, "tasks", "github_dequeue_reason")? {
        return Ok(());
    }
    tx.execute(
        "UPDATE tasks
         SET github_dequeue_reason = NULL,
             github_dequeue_pr_url = NULL,
             github_dequeue_at = NULL,
             github_dequeue_head_sha = NULL
         WHERE id = ?1 AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = ?2)",
        rusqlite::params![work_item_id, pr_url],
    )?;
    Ok(())
}

fn github_dequeue_is(reason: Option<&str>, expected: &str) -> bool {
    reason.is_some_and(|value| value.eq_ignore_ascii_case(expected))
}

/// Item-scoped board_changes for Trunk intents and conflict-resolution rows
/// that `load_signals` reads. Named `board_changes_*` so
/// `board_projection_schema::refine_triggers` recreates them.
pub(super) fn install_journal_triggers(conn: &Connection) -> Result<()> {
    if table_exists(conn, "trunk_merge_intents")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_trunk_merge_intents_INSERT
             AFTER INSERT ON trunk_merge_intents BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'trunk_merge_intents' WHERE NEW.work_item_id IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_trunk_merge_intents_UPDATE
             AFTER UPDATE OF work_item_id, pr_url, status, last_trunk_state ON trunk_merge_intents BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'trunk_merge_intents' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_trunk_merge_intents_DELETE
             AFTER DELETE ON trunk_merge_intents BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'trunk_merge_intents' WHERE OLD.work_item_id IS NOT NULL;
             END;",
        )?;
    }
    if table_exists(conn, "conflict_resolutions")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_conflict_resolutions_INSERT
             AFTER INSERT ON conflict_resolutions BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'conflict_resolutions' WHERE NEW.work_item_id IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_conflict_resolutions_UPDATE
             AFTER UPDATE OF work_item_id, status, revision_task_id ON conflict_resolutions BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'conflict_resolutions' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_conflict_resolutions_DELETE
             AFTER DELETE ON conflict_resolutions BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'conflict_resolutions' WHERE OLD.work_item_id IS NOT NULL;
             END;",
        )?;
    }
    Ok(())
}

fn sql_placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// Latest relevant Trunk merge intent row for a card's current PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrunkIntentSummary {
    pub status: String,
    pub last_trunk_state: Option<String>,
}

/// Per-task signals loaded from side tables in batch.
#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct MergeBlockingSignals {
    pub trunk_intent: Option<TrunkIntentSummary>,
    pub has_active_conflict_resolution: bool,
    pub stopped_conflict_reason: Option<String>,
    pub has_github_ci_eviction: bool,
    pub has_github_conflict_eviction: bool,
    pub pr_head_sha: Option<String>,
}

/// Attach `merge_blocking_state` to every non-revision, non-terminal PR-bearing
/// task and chore. Errors are non-fatal (logged and ignored, leaving the field
/// `None`).
pub(crate) fn attach(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let candidates: Vec<(&str, &str)> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| task.kind != TaskKind::Revision && !task.status.is_terminal())
        .filter_map(|task| task.pr_url.as_deref().map(|pr| (task.id.as_str(), pr)))
        .collect();
    if candidates.is_empty() {
        return;
    }

    let signals = match load_signals(conn, &candidates) {
        Ok(signals) => signals,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to attach merge_blocking_state; ignoring");
            return;
        }
    };

    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if task.kind == TaskKind::Revision || task.status.is_terminal() || task.pr_url.is_none() {
            task.merge_blocking_state = None;
            continue;
        }
        let sig = signals.get(&task.id);
        task.merge_blocking_state = resolve(task, sig);
        apply_stale_head_on_intent(task, sig);
    }
}

fn load_signals(conn: &Connection, candidates: &[(&str, &str)]) -> Result<HashMap<String, MergeBlockingSignals>> {
    let ids: Vec<&str> = candidates.iter().map(|(id, _)| *id).collect();
    let pr_by_id: HashMap<&str, &str> = candidates.iter().copied().collect();
    let placeholders = sql_placeholders(ids.len());

    let mut result: HashMap<String, MergeBlockingSignals> = HashMap::new();

    // 0. Current PR head SHA per candidate so ended merge requests on older
    //    heads can be identified and cleared once a later check covers them.
    if table_has_column(conn, "tasks", "pr_head_sha")? {
        let head_sql = format!("SELECT id, pr_head_sha FROM tasks WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare(&head_sql)?;
        let head_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?)?;
        for (id, pr_head_sha) in head_rows {
            if let Some(sha) = pr_head_sha.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
                result.entry(id).or_default().pr_head_sha = Some(sha);
            }
        }
    }

    // 1. Latest Trunk merge intent per work_item_id matching the current PR.
    //    Active rows take precedence over terminal ones; among terminal ones,
    //    most recently inserted wins.
    let trunk_sql = format!(
        "SELECT work_item_id, pr_url, status, last_trunk_state
         FROM trunk_merge_intents
         WHERE work_item_id IN ({placeholders})
         ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, rowid DESC"
    );
    let mut stmt = conn.prepare(&trunk_sql)?;
    let trunk_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?)?;
    for (work_item_id, pr_url, status, last_trunk_state) in trunk_rows {
        if pr_by_id.get(work_item_id.as_str()).copied() != Some(pr_url.as_str()) {
            continue;
        }
        let entry = result.entry(work_item_id).or_default();
        if entry.trunk_intent.is_none() {
            entry.trunk_intent = Some(TrunkIntentSummary {
                status,
                last_trunk_state,
            });
        }
    }

    // 2. Active conflict-resolution attempts (pending/running) whose revision
    //    is not deleted or terminal/blocked, and that have not been overtaken
    //    by a newer terminal attempt on the same PR; plus stopped conflict
    //    remediation (`failed` or non-superseded `abandoned`) on the latest
    //    actionable attempt for the PR.
    let conflict_sql = format!(
        "SELECT cr.work_item_id, cr.pr_url
         FROM conflict_resolutions cr
         LEFT JOIN tasks rt ON rt.id = cr.revision_task_id
         WHERE cr.work_item_id IN ({placeholders})
           AND cr.status IN ('pending', 'running')
           AND (cr.revision_task_id IS NULL
                OR (rt.deleted_at IS NULL AND rt.archived_at IS NULL AND rt.status IN ('todo', 'active')))
           AND NOT EXISTS (
               SELECT 1 FROM conflict_resolutions newer
                WHERE newer.work_item_id = cr.work_item_id
                  AND newer.pr_url = cr.pr_url
                  AND newer.id != cr.id
                  AND newer.status IN ('succeeded', 'failed', 'abandoned')
                  AND newer.event_source NOT IN ('speculative_predicted', 'ci_merge_rebase')
                  AND newer.deferral_end_reason IS NULL
                  AND (CAST(newer.created_at AS INTEGER) > CAST(cr.created_at AS INTEGER)
                       OR (newer.created_at = cr.created_at AND newer.rowid > cr.rowid))
           )"
    );
    let mut stmt = conn.prepare(&conflict_sql)?;
    let resolving_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?)?;
    for (work_item_id, pr_url) in resolving_rows {
        if pr_by_id.get(work_item_id.as_str()).copied() == Some(pr_url.as_str()) {
            result.entry(work_item_id).or_default().has_active_conflict_resolution = true;
        }
    }

    let stopped_sql = format!(
        "SELECT cr.work_item_id, cr.pr_url, cr.status, cr.failure_reason,
                EXISTS (
                    SELECT 1 FROM tasks rt
                     WHERE rt.parent_task_id = cr.work_item_id
                       AND rt.kind = 'revision'
                       AND rt.created_via LIKE 'merge-conflict:%'
                       AND rt.deleted_at IS NULL
                       AND rt.archived_at IS NULL
                       AND rt.status IN ('todo', 'active')
                       AND (EXISTS (
                                SELECT 1 FROM work_executions we
                                 WHERE we.work_item_id = rt.id
                                   AND we.kind = 'revision_implementation'
                                   AND we.status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')
                            )
                            OR (rt.status = 'todo' AND rt.autostart != 0))
                       AND (CAST(rt.created_at AS INTEGER) >= CAST(cr.created_at AS INTEGER)
                            OR CAST(rt.updated_at AS INTEGER) >= CAST(cr.created_at AS INTEGER))
                )
           FROM conflict_resolutions cr
          WHERE cr.work_item_id IN ({placeholders})
            AND cr.event_source NOT IN ('speculative_predicted', 'ci_merge_rebase')
            AND cr.status != 'deferred'
            AND cr.deferral_end_reason IS NULL
          ORDER BY CAST(cr.created_at AS INTEGER) DESC, cr.rowid DESC"
    );
    let mut stmt = conn.prepare(&stopped_sql)?;
    let stopped_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, bool>(4)?,
        ))
    })?)?;
    let mut seen_latest_conflict: HashSet<String> = HashSet::new();
    for (work_item_id, pr_url, status, failure_reason, has_newer_revision) in stopped_rows {
        if pr_by_id.get(work_item_id.as_str()).copied() != Some(pr_url.as_str()) {
            continue;
        }
        if !seen_latest_conflict.insert(work_item_id.clone()) {
            continue;
        }
        let is_stopped = status == "failed"
            || (status == "abandoned"
                && !matches!(
                    failure_reason.as_deref(),
                    Some(
                        crate::merge_conflict_merging::SUPERSEDED_STALE_HEAD
                            | "superseded_by_newer_attempt"
                            | "retry_abandoned_still_conflicting"
                    )
                ));
        if is_stopped && !has_newer_revision {
            let entry = result.entry(work_item_id).or_default();
            if !entry.has_active_conflict_resolution {
                entry.stopped_conflict_reason = Some(failure_reason.unwrap_or_default());
            }
        }
    }

    // 3. GitHub merge-queue dequeue cause, stored on the task independently of
    //    a Boss standing request and still mirrored on an active merge_intents
    //    row (`failed_checks` via last_dequeue_reason or fix_owed_since;
    //    `merge_conflict` via last_dequeue_reason).
    if table_has_column(conn, "tasks", "github_dequeue_reason")? {
        let dep_sql = format!(
            "SELECT id, github_dequeue_pr_url, github_dequeue_reason
             FROM tasks
             WHERE id IN ({placeholders})
               AND github_dequeue_reason IS NOT NULL
               AND (lower(github_dequeue_reason) != 'failed_checks'
                    OR github_dequeue_head_sha IS NULL
                    OR pr_head_sha IS NULL
                    OR github_dequeue_head_sha = pr_head_sha)"
        );
        let mut stmt = conn.prepare(&dep_sql)?;
        let dep_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?)?;
        for (id, pr_url, dequeue_reason) in dep_rows {
            if pr_by_id.get(id.as_str()).copied() != pr_url.as_deref() {
                continue;
            }
            let entry = result.entry(id).or_default();
            apply_github_dequeue_reason(entry, dequeue_reason.as_deref(), None);
        }
    }
    let gh_eviction_sql = format!(
        "SELECT work_item_id, last_dequeue_reason, fix_owed_since
         FROM merge_intents
         WHERE work_item_id IN ({placeholders})
           AND status = '{MERGE_INTENT_ACTIVE}'
           AND (last_dequeue_reason = 'merge_conflict' OR EXISTS (
               SELECT 1 FROM tasks t WHERE t.id = merge_intents.work_item_id
                 AND (t.github_dequeue_head_sha IS NULL OR t.pr_head_sha IS NULL
                      OR t.github_dequeue_head_sha = t.pr_head_sha)))"
    );
    let mut stmt = conn.prepare(&gh_eviction_sql)?;
    let gh_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?)?;
    for (id, last_dequeue_reason, fix_owed_since) in gh_rows {
        apply_github_dequeue_reason(
            result.entry(id).or_default(),
            last_dequeue_reason.as_deref(),
            fix_owed_since,
        );
    }

    Ok(result)
}

fn apply_github_dequeue_reason(
    entry: &mut MergeBlockingSignals,
    last_dequeue_reason: Option<&str>,
    fix_owed_since: Option<String>,
) {
    if github_dequeue_is(last_dequeue_reason, GITHUB_DEQUEUE_MERGE_CONFLICT) {
        entry.has_github_conflict_eviction = true;
    } else if github_dequeue_is(last_dequeue_reason, GITHUB_DEQUEUE_FAILED_CHECKS) || fix_owed_since.is_some() {
        entry.has_github_ci_eviction = true;
    }
}

/// Pure state-to-card mapping for merge-blocking states.
pub(crate) fn resolve(task: &Task, signals: Option<&MergeBlockingSignals>) -> Option<MergeBlockingState> {
    if task.kind == TaskKind::Revision || task.status.is_terminal() || task.pr_url.is_none() {
        return None;
    }

    let trunk_intent = signals.and_then(|s| s.trunk_intent.as_ref());
    let has_active_trunk_intent = trunk_intent.is_some_and(|i| i.status == "active");
    let has_active_conflict_resolution = signals.is_some_and(|s| s.has_active_conflict_resolution);
    let stopped_conflict_reason = signals.and_then(|s| s.stopped_conflict_reason.as_deref());
    let has_github_ci_eviction = signals.is_some_and(|s| s.has_github_ci_eviction);
    let has_github_conflict_eviction = signals.is_some_and(|s| s.has_github_conflict_eviction);

    let is_pr_conflicting = task.pr_mergeable_state.as_deref() == Some("conflicting");
    let is_conflict_blocked = task.blocked_reason.as_deref() == Some("merge_conflict");
    let is_trunk_conflict = has_active_trunk_intent
        && trunk_intent.and_then(|i| i.last_trunk_state.as_deref()) == Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT);
    // Any live GitHub submission (queued or auto-merge armed) is a resubmit.
    // `resolving_conflicts` is the engine still fixing the eviction, not a
    // new submission, so it does not clear the badge here — rule 1 already
    // mapped that case to Resolving conflict.
    let live_github_submission = task
        .merge_queue_state
        .as_deref()
        .is_some_and(|state| state != RESOLVING_MERGE_CONFLICT);

    // 1. Boss is already resolving the conflict (running or queued). Never
    //    claim "Resolving conflict" when automatic conflict resolution has
    //    already stopped (`failed` or non-superseded `abandoned`) without a
    //    newer active conflict revision.
    let is_resolving_conflict = task.merge_queue_state.as_deref() == Some(RESOLVING_MERGE_CONFLICT)
        || (has_active_conflict_resolution
            && (is_pr_conflicting || is_conflict_blocked || is_trunk_conflict || has_github_conflict_eviction))
        || (is_conflict_blocked
            && stopped_conflict_reason.is_none()
            && task.has_in_progress_revision
            && !task.in_revision_blocked_only);
    if is_resolving_conflict {
        return Some(resolving_conflict());
    }

    // 2. Trunk merge queue rejection / eviction states.
    if let Some(trunk) = trunk_intent {
        if trunk.status == "active" {
            match trunk.last_trunk_state.as_deref() {
                Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT) => {
                    return Some(queue_rejected_conflict());
                }
                Some("failed" | "pending_failure") => {
                    if is_pr_conflicting || is_conflict_blocked {
                        return Some(queue_rejected_conflict());
                    }
                    return Some(queue_rejected_ci());
                }
                Some(TRUNK_INTENT_SUBMIT_FAILED) => {
                    return Some(queue_rejected(
                        "Merge queue submission failed",
                        "Submitting this pull request to the merge queue failed.",
                    ));
                }
                _ => {}
            }
        } else if trunk.status == "base_branch_mismatch" {
            return Some(queue_rejected(
                "Merge queue rejected: pull request targets the wrong branch",
                "The merge queue rejected this pull request because its base branch does not match the queue target.",
            ));
        } else if trunk.status == "exhausted" {
            return Some(queue_rejected(
                "Merge queue rejected; automatic retries exhausted",
                "The merge queue rejected this pull request and automatic retries are exhausted.",
            ));
        }
    }

    // 3. GitHub merge-queue eviction. Conflict eviction is independent of
    // current mergeability; a later resubmission (new intent) or a live
    // GitHub submission (queued / auto-merge armed) clears it. An in-flight
    // resolution already matched rule 1.
    if !live_github_submission {
        if has_github_conflict_eviction {
            return Some(queue_rejected_conflict());
        }
        if has_github_ci_eviction {
            return Some(queue_rejected_ci());
        }
    }

    // An unrelated revision can invalidate the merge intent, but it does not
    // resolve the stopped conflict. Keep the required human action visible.
    if (is_pr_conflicting || is_conflict_blocked) && stopped_conflict_reason.is_some() {
        return Some(stopped_conflict(task));
    }

    // 4. Ended standing merge request that needs attention on this card.
    // A lapsed hand removal is informational: the PR is mergeable again and
    // the person can merge when ready. It must not demote Ready.
    // When the PR head has moved past `decided_head_sha` and a later check
    // covers the current head, stop gating/alarming on the stale head.
    // Otherwise, when the head moved without a covering check yet, say which
    // older head the warning applies to.
    if let Some(intent) = task.merge_intent.as_ref()
        && matches!(
            intent.status.as_str(),
            MERGE_INTENT_NEEDS_REVIEW | MERGE_INTENT_LAPSED | MERGE_INTENT_INVALIDATED
        )
    {
        let current_head = signals
            .and_then(|s| s.pr_head_sha.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let decided_head = intent
            .decided_head_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let older_head = match (decided_head, current_head) {
            (Some(decided), Some(current)) if !same_head_sha(decided, current) => {
                if later_check_covers_current_head(task, current) {
                    None
                } else {
                    Some((decided, current))
                }
            }
            _ => None,
        };
        let suppress_stale_intent =
            matches!((decided_head, current_head), (Some(d), Some(c)) if !same_head_sha(d, c)) && older_head.is_none();
        if !suppress_stale_intent {
            let base_detail = if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE) {
                intent
                    .detail
                    .clone()
                    .unwrap_or_else(|| "Removed from the merge queue".to_owned())
            } else {
                intent
                    .detail
                    .clone()
                    .unwrap_or_else(|| "Merge request needs attention".to_owned())
            };
            let detail = match older_head {
                Some((decided, current)) => annotate_older_head_detail(&base_detail, decided, current),
                None => base_detail,
            };
            return Some(MergeBlockingState {
                kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
                badge_label: "Merge blocked".to_owned(),
                status_line: detail.clone(),
                tooltip: detail,
            });
        }
    }

    // 5. GitHub PR merge conflict. A deferred conflict still shows a badge;
    //    wording says resolution waits for a merge request. Lane/readiness
    //    stay independent (`classify_review_section`).
    let merge_requested = task.merge_intent.as_ref().is_some_and(|i| i.is_active()) || has_active_trunk_intent;
    if is_pr_conflicting || is_conflict_blocked {
        if is_pr_conflicting && task.conflict_resolution_deferred && !merge_requested && !is_conflict_blocked {
            return Some(deferred_conflict());
        }
        return Some(conflict());
    }

    None
}

fn stopped_conflict(task: &Task) -> MergeBlockingState {
    let tooltip = task
        .blocked_detail
        .as_deref()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            "Automatic conflict resolution stopped after repeated attempts and needs a human.".to_owned()
        });
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict — needs a human".to_owned(),
        status_line: "Automatic conflict resolution stopped — needs a human".to_owned(),
        tooltip,
    }
}

fn same_head_sha(lhs: &str, rhs: &str) -> bool {
    let a = lhs.trim();
    let b = rhs.trim();
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    a.len() >= 7
        && b.len() >= 7
        && (a.to_ascii_lowercase().starts_with(&b.to_ascii_lowercase())
            || b.to_ascii_lowercase().starts_with(&a.to_ascii_lowercase()))
}

fn later_check_covers_current_head(task: &Task, current_head: &str) -> bool {
    // CI success is not bound to a head SHA on the task row. Treating a
    // leftover `ci_required_state == success` as covering the current head
    // would drop the older-head warning after a push that has not been
    // checked yet. Only an AI review recorded against this head covers it.
    task.last_reviewed_sha
        .as_deref()
        .is_some_and(|sha| same_head_sha(sha, current_head))
        && matches!(
            task.ai_review_state.as_deref(),
            Some(
                super::AI_REVIEW_STATE_REVIEWED_ALL_CLEAR
                    | super::AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
                    | super::AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS
            )
        )
}

/// Stamp `MergeIntent::stale_head_sha` from the current PR head so clients
/// render engine-owned staleness instead of guessing from detail length.
fn apply_stale_head_on_intent(task: &mut Task, signals: Option<&MergeBlockingSignals>) {
    let Some(intent) = task.merge_intent.as_mut() else {
        return;
    };
    if intent.is_active()
        || !matches!(
            intent.status.as_str(),
            MERGE_INTENT_NEEDS_REVIEW | MERGE_INTENT_LAPSED | MERGE_INTENT_INVALIDATED
        )
    {
        intent.stale_head_sha = None;
        return;
    }
    let current_head = signals
        .and_then(|s| s.pr_head_sha.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let decided_head = intent
        .decided_head_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    intent.stale_head_sha = match (decided_head, current_head) {
        (Some(decided), Some(current)) if !same_head_sha(decided, current) => Some(decided.to_owned()),
        _ => None,
    };
}

fn short_sha(sha: &str) -> &str {
    let trimmed = sha.trim();
    &trimmed[..trimmed.len().min(7)]
}

fn annotate_older_head_detail(detail: &str, decided: &str, current: &str) -> String {
    let decided_short = short_sha(decided);
    let current_short = short_sha(current);
    for prefix in ["Review before merging again:", "Review before merging:"] {
        if let Some(rest) = detail.strip_prefix(prefix) {
            let label = prefix.trim_end_matches(':');
            let rest = rest.trim_start();
            return format!("{label} (older head {decided_short}, current head {current_short}): {rest}");
        }
    }
    format!("For older head {decided_short} (current head {current_short}): {detail}")
}

fn resolving_conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned(),
        badge_label: "Resolving conflict".to_owned(),
        status_line: "Resolving merge conflict".to_owned(),
        tooltip: "Boss is resolving a merge conflict on this pull request.".to_owned(),
    }
}

fn conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict".to_owned(),
        status_line: "Pull request has merge conflicts".to_owned(),
        tooltip: "This pull request has merge conflicts with its base branch.".to_owned(),
    }
}

fn deferred_conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict".to_owned(),
        status_line: "Pull request has merge conflicts; resolution waits for a merge request".to_owned(),
        tooltip:
            "This pull request has merge conflicts with its base branch. Resolution waits until someone asks to merge."
                .to_owned(),
    }
}

fn queue_rejected(status_line: &str, tooltip: &str) -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED.to_owned(),
        badge_label: "Queue rejected".to_owned(),
        status_line: status_line.to_owned(),
        tooltip: tooltip.to_owned(),
    }
}

fn queue_rejected_conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT.to_owned(),
        badge_label: "Queue rejected: conflict".to_owned(),
        status_line: "Merge queue rejected due to a merge conflict".to_owned(),
        tooltip: "The merge queue rejected this pull request because of a merge conflict.".to_owned(),
    }
}

fn queue_rejected_ci() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI.to_owned(),
        badge_label: "Queue rejected: CI".to_owned(),
        status_line: "Merge queue rejected due to failing checks".to_owned(),
        tooltip: "The merge queue evicted this pull request because required checks failed.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TrunkMergeIntentInsertInput;
    use crate::WorkDb;
    use crate::test_support::{create_test_chore_manual, create_test_product_named};
    use boss_protocol::{
        CreateExecutionInput, ExecutionKind, ExecutionStatus, MERGE_BLOCKING_KIND_CONFLICT,
        MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI,
        MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_INVALIDATED,
        MERGE_INTENT_LAPSED, MERGE_INTENT_REASON_ATTEMPT_ENDED, MergeIntent, ReviewSection, TaskStatus, WorkItemPatch,
    };
    use std::path::PathBuf;

    fn test_db() -> WorkDb {
        WorkDb::open(PathBuf::from(":memory:")).unwrap()
    }

    fn get_chore(db: &WorkDb, product_id: &str, chore_id: &str) -> Task {
        db.get_work_tree(product_id)
            .unwrap()
            .chores
            .into_iter()
            .find(|c| c.id == chore_id)
            .unwrap()
    }

    const PR: &str = "https://github.com/brianduff/flunge/pull/2143";

    fn set_pr_fields(db: &WorkDb, id: &str, ci_state: &str, mergeable_state: &str) {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET ci_required_state = ?2, pr_mergeable_state = ?3 WHERE id = ?1",
            rusqlite::params![id, ci_state, mergeable_state],
        )
        .unwrap();
    }

    fn seed_review_chore(db: &WorkDb, name: &str) -> (String, String) {
        let product = create_test_product_named(db, &format!("Prod-{name}"));
        let chore = create_test_chore_manual(db, product.id.clone(), name);
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        set_pr_fields(db, &chore.id, "success", "mergeable");
        mark_head_reviewed_clean(db, &chore.id);
        (product.id, chore.id)
    }

    fn mark_head_reviewed_clean(db: &WorkDb, work_item_id: &str) {
        const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
                rusqlite::params![work_item_id, HEAD],
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            work_item_id,
            &crate::ReviewVerdictInput {
                head_sha: Some(HEAD.to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }

    fn trunk_input(work_item_id: &str) -> TrunkMergeIntentInsertInput {
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(work_item_id)
            .pr_url(PR)
            .pr_number(2143)
            .repo("brianduff/flunge")
            .target_branch("main")
            .build()
    }

    #[test]
    fn trunk_superseded_by_conflict_surfaces_on_card_and_blocks_ready_section() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "trunk-conflict");
        let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .unwrap();

        let tree = db.get_work_tree(&product_id).unwrap();
        let card = tree.chores.iter().find(|c| c.id == chore_id).unwrap();
        let blocking = card
            .merge_blocking_state
            .as_ref()
            .expect("Trunk conflict rejection must surface on the card");
        assert_eq!(blocking.kind, "queue_rejected_conflict");
        assert_eq!(blocking.badge_label, "Queue rejected: conflict");
        assert!(!blocking.status_line.contains("boss:"));
        assert!(!card.ready_for_review, "rejected PR must not be ready_for_review");
        assert_eq!(card.review_section, Some(ReviewSection::Blocked));

        // Clearing when resubmitted and back in queue clears the badge.
        db.record_trunk_merge_intent_state(&intent.id, "pending").unwrap();
        let tree_after = db.get_work_tree(&product_id).unwrap();
        let card_after = tree_after.chores.iter().find(|c| c.id == chore_id).unwrap();
        assert_eq!(card_after.merge_blocking_state, None);
    }

    #[test]
    fn trunk_failed_eviction_surfaces_queue_rejected_ci_and_clears_on_merge() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "trunk-ci");
        let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "queue_rejected_ci");
        assert_eq!(blocking.badge_label, "Queue rejected: CI");

        // Merging clears the blocking state.
        db.update_work_item(
            &chore_id,
            WorkItemPatch {
                status: Some("done".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let done_card = get_chore(&db, &product_id, &chore_id);
        assert_eq!(done_card.status, TaskStatus::Done);
        assert_eq!(done_card.merge_blocking_state, None);
    }

    #[test]
    fn trunk_submit_failed_base_mismatch_and_exhausted_surface_queue_rejected() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "trunk-other");
        let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();

        db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUBMIT_FAILED)
            .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");
        assert_eq!(
            item.merge_blocking_state.as_ref().unwrap().badge_label,
            "Queue rejected"
        );

        db.retire_trunk_merge_intent(&intent.id, "base_branch_mismatch")
            .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");

        let intent2 = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
        db.retire_trunk_merge_intent(&intent2.id, "exhausted").unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");
    }

    #[test]
    fn github_conflict_and_active_resolution_precedence() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-conflict");
        set_pr_fields(&db, &chore_id, "success", "conflicting");

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "conflict");
        assert_eq!(blocking.badge_label, "Conflict");

        // When a conflict resolution attempt is running, show Resolving conflict instead.
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO conflict_resolutions
                 (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, created_at)
             VALUES ('crz_1', ?1, ?2, ?3, 2143, 'feat', 'main', 'running', '100')",
            rusqlite::params![chore_id, product_id, PR],
        )
        .unwrap();
        drop(conn);

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "resolving_conflict");
        assert_eq!(blocking.badge_label, "Resolving conflict");
    }

    #[test]
    fn github_merge_queue_ci_eviction_and_ended_intent_surface() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-mq");
        let intent = db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "failed_checks", i64::MAX / 2, None)
            .unwrap();

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "queue_rejected_ci");
        assert_eq!(blocking.badge_label, "Queue rejected: CI");
        assert!(!item.ready_for_review);
        assert_eq!(item.review_section, Some(ReviewSection::Blocked));

        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_head_sha = 'bbbbbbb' WHERE id = ?1", [&chore_id])
            .unwrap();
        db.end_merge_intent(
            &intent.id,
            &crate::MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
                detail: Some("Review the change, then merge again.".to_owned()),
                decided_head_sha: Some("bbbbbbb".to_owned()),
            },
        )
        .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(blocking.badge_label, "Merge blocked");
        assert_eq!(blocking.status_line, "Review the change, then merge again.");
        assert!(
            item.ready_for_review,
            "needs_review is informational, not a Ready demotion"
        );
        assert_eq!(item.review_section, Some(ReviewSection::Ready));
    }

    fn base_task() -> Task {
        let mut t = Task::builder()
            .id("t1")
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("n")
            .description("")
            .status(TaskStatus::InReview)
            .created_at("")
            .updated_at("")
            .pr_url(PR)
            .build();
        t.pr_mergeable_state = Some("mergeable".to_owned());
        t
    }

    fn ended_intent(status: &str, reason: Option<&str>, detail: Option<&str>) -> MergeIntent {
        MergeIntent::builder()
            .id("mi1")
            .work_item_id("t1")
            .pr_url(PR)
            .status(status)
            .maybe_reason(reason)
            .maybe_detail(detail)
            .requested_at("1")
            .build()
    }

    fn kind_of(task: &Task, signals: MergeBlockingSignals) -> Option<String> {
        resolve(task, Some(&signals)).map(|s| s.kind)
    }

    #[test]
    fn resolve_maps_each_rule_and_precedence_pair() {
        struct Case {
            name: &'static str,
            task: Task,
            signals: MergeBlockingSignals,
            expect: Option<&'static str>,
        }
        let trunk = |status: &str, last: Option<&str>| MergeBlockingSignals {
            trunk_intent: Some(TrunkIntentSummary {
                status: status.to_owned(),
                last_trunk_state: last.map(str::to_owned),
            }),
            ..MergeBlockingSignals::default()
        };
        let cases = [
            Case {
                name: "trunk failed + conflicting PR is queue_rejected_conflict",
                task: {
                    let mut t = base_task();
                    t.pr_mergeable_state = Some("conflicting".to_owned());
                    t
                },
                signals: trunk("active", Some("failed")),
                expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
            },
            Case {
                name: "trunk pending_failure + conflicting PR is queue_rejected_conflict",
                task: {
                    let mut t = base_task();
                    t.pr_mergeable_state = Some("conflicting".to_owned());
                    t
                },
                signals: trunk("active", Some("pending_failure")),
                expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
            },
            Case {
                name: "trunk failed without conflict is queue_rejected_ci",
                task: base_task(),
                signals: trunk("active", Some("failed")),
                expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI),
            },
            Case {
                name: "blocked_reason merge_conflict without a running revision is conflict",
                task: {
                    let mut t = base_task();
                    t.blocked_reason = Some("merge_conflict".to_owned());
                    t
                },
                signals: MergeBlockingSignals::default(),
                expect: Some(MERGE_BLOCKING_KIND_CONFLICT),
            },
            Case {
                name: "blocked_reason merge_conflict with an in-progress revision is resolving",
                task: {
                    let mut t = base_task();
                    t.blocked_reason = Some("merge_conflict".to_owned());
                    t.has_in_progress_revision = true;
                    t
                },
                signals: MergeBlockingSignals::default(),
                expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            },
            Case {
                name: "merge_queue_state resolving_conflicts is resolving",
                task: {
                    let mut t = base_task();
                    t.merge_queue_state = Some(RESOLVING_MERGE_CONFLICT.to_owned());
                    t
                },
                signals: MergeBlockingSignals::default(),
                expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            },
            Case {
                name: "deferred conflict without a merge request still shows conflict",
                task: {
                    let mut t = base_task();
                    t.pr_mergeable_state = Some("conflicting".to_owned());
                    t.conflict_resolution_deferred = true;
                    t
                },
                signals: MergeBlockingSignals::default(),
                expect: Some(MERGE_BLOCKING_KIND_CONFLICT),
            },
            Case {
                name: "removed_from_merge_queue ended intent is merge_blocked",
                task: {
                    let mut t = base_task();
                    t.merge_intent = Some(ended_intent(
                        MERGE_INTENT_LAPSED,
                        Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE),
                        Some("Removed from the merge queue"),
                    ));
                    t
                },
                signals: MergeBlockingSignals::default(),
                expect: Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
            },
            Case {
                name: "lapsed ended intent is merge_blocked",
                task: {
                    let mut t = base_task();
                    t.merge_intent = Some(ended_intent(
                        MERGE_INTENT_LAPSED,
                        Some(MERGE_INTENT_REASON_ATTEMPT_ENDED),
                        Some("Merge again to retry"),
                    ));
                    t
                },
                signals: MergeBlockingSignals::default(),
                expect: Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
            },
            Case {
                name: "invalidated ended intent is merge_blocked",
                task: {
                    let mut t = base_task();
                    t.merge_intent = Some(ended_intent(MERGE_INTENT_INVALIDATED, None, None));
                    t
                },
                signals: MergeBlockingSignals::default(),
                expect: Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
            },
            Case {
                name: "active conflict resolution outranks Trunk superseded_by_conflict",
                task: {
                    let mut t = base_task();
                    t.pr_mergeable_state = Some("conflicting".to_owned());
                    t
                },
                signals: MergeBlockingSignals {
                    trunk_intent: Some(TrunkIntentSummary {
                        status: "active".to_owned(),
                        last_trunk_state: Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT.to_owned()),
                    }),
                    has_active_conflict_resolution: true,
                    ..MergeBlockingSignals::default()
                },
                expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            },
            Case {
                name: "GitHub conflict eviction on a mergeable PR is queue_rejected_conflict",
                task: base_task(),
                signals: MergeBlockingSignals {
                    has_github_conflict_eviction: true,
                    ..MergeBlockingSignals::default()
                },
                expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
            },
            Case {
                name: "active resolution outranks GitHub conflict eviction",
                task: base_task(),
                signals: MergeBlockingSignals {
                    has_github_conflict_eviction: true,
                    has_active_conflict_resolution: true,
                    ..MergeBlockingSignals::default()
                },
                expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            },
            Case {
                name: "queued membership clears a stale GitHub eviction presentation",
                task: {
                    let mut t = base_task();
                    t.merge_queue_state = Some("queued".to_owned());
                    t
                },
                signals: MergeBlockingSignals {
                    has_github_conflict_eviction: true,
                    ..MergeBlockingSignals::default()
                },
                expect: None,
            },
            Case {
                name: "auto_merge_enabled after a conflict eviction is treated as resubmitted",
                task: {
                    let mut t = base_task();
                    t.merge_queue_state = Some("auto_merge_enabled".to_owned());
                    t
                },
                signals: MergeBlockingSignals {
                    has_github_conflict_eviction: true,
                    ..MergeBlockingSignals::default()
                },
                expect: None,
            },
        ];
        for case in cases {
            assert_eq!(
                kind_of(&case.task, case.signals).as_deref(),
                case.expect,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn deferred_conflict_without_merge_request_shows_waiting_wording_and_stays_ready() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "deferred-conflict");
        set_pr_fields(&db, &chore_id, "success", "conflicting");
        db.record_conflict_deferral(
            crate::ConflictResolutionInsertInput::builder()
                .product_id(&product_id)
                .work_item_id(&chore_id)
                .pr_url(PR)
                .pr_number(2143)
                .head_branch("feat")
                .base_branch("main")
                .build(),
        )
        .unwrap();

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
        assert!(
            blocking.status_line.contains("resolution waits for a merge request"),
            "{}",
            blocking.status_line
        );
        assert!(item.conflict_resolution_deferred);
        assert!(!item.ready_for_review);
        assert_eq!(item.review_section, Some(ReviewSection::Ready));
    }

    #[test]
    fn github_conflict_eviction_on_mergeable_pr_and_clears_on_resubmit() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-conflict-evict");
        db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "merge_conflict", i64::MAX / 2, None)
            .unwrap();

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT);
        assert_eq!(item.pr_mergeable_state.as_deref(), Some("mergeable"));

        db.record_merge_intent(&chore_id, PR, Some("bbbbbbb")).unwrap();
        let after = get_chore(&db, &product_id, &chore_id);
        assert_eq!(after.merge_blocking_state, None);
    }

    #[test]
    fn github_conflict_eviction_without_merge_intent_and_clears_on_github_resubmit() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-origin-evict");
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "MERGE_CONFLICT", i64::MAX / 2, None)
            .unwrap();

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT);
        assert!(item.merge_intent.is_none());
        assert!(!item.ready_for_review);
        assert_eq!(item.review_section, Some(ReviewSection::Blocked));

        db.record_github_merge_intent(
            crate::GithubMergeIntentInsertInput::builder()
                .work_item_id(chore_id.clone())
                .pr_url(PR)
                .head_sha("bbbbbbb")
                .build(),
            "{}",
        )
        .unwrap();
        let after = get_chore(&db, &product_id, &chore_id);
        assert_eq!(after.merge_blocking_state, None);
    }

    #[test]
    fn uppercase_github_dequeue_reasons_badge_and_survive_fix_owed_clear() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-case");
        db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "MERGE_CONFLICT", i64::MAX / 2, None)
            .unwrap();
        let conflict = get_chore(&db, &product_id, &chore_id);
        assert_eq!(
            conflict.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT)
        );

        db.record_merge_intent(&chore_id, PR, Some("bbbbbbb")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "FAILED_CHECKS", i64::MAX / 2, None)
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE merge_intents SET fix_owed_since = NULL", [])
            .unwrap();
        let ci = get_chore(&db, &product_id, &chore_id);
        assert_eq!(
            ci.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI),
            "uppercase FAILED_CHECKS must keep the CI badge after the owed fix is satisfied"
        );
    }

    #[test]
    fn auto_merge_enabled_after_conflict_dequeue_clears_the_eviction_badge() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-rearm");
        db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "merge_conflict", i64::MAX / 2, None)
            .unwrap();
        db.set_task_merge_queue_state(&chore_id, Some("auto_merge_enabled"), Some("{}"))
            .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        assert_eq!(item.merge_blocking_state, None);
        assert_eq!(item.merge_queue_state.as_deref(), Some("auto_merge_enabled"));
    }

    #[test]
    fn lapsed_removed_from_merge_queue_stays_ready() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-lapsed-removal");
        db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "manual_removal", i64::MAX / 2, None)
            .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert!(item.ready_for_review);
        assert_eq!(item.review_section, Some(ReviewSection::Ready));
    }

    #[test]
    fn warm_board_projection_updates_when_only_trunk_or_conflict_resolution_changes() {
        use crate::board_caches::BoardCaches;
        use crate::board_projection::CachedProjection;
        use boss_metrics::population_timing::PopulationTrace;

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "warm-journal");
        let mut model: Option<CachedProjection> = None;
        let mut card = || {
            let (tree, _) = db
                .refresh_board_projection(
                    &product_id,
                    &mut model,
                    &mut PopulationTrace::disabled(),
                    &BoardCaches::default(),
                    100,
                )
                .unwrap();
            assert_eq!(
                serde_json::to_value(&tree).unwrap(),
                serde_json::to_value(db.get_work_tree_at(&product_id, 100).unwrap()).unwrap(),
                "incremental board must match a full rebuild"
            );
            tree.chores.into_iter().find(|c| c.id == chore_id).unwrap()
        };

        let initial = card();
        assert_eq!(initial.merge_blocking_state, None);
        assert_eq!(initial.review_section, Some(ReviewSection::Ready));

        let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .unwrap();
        let rejected = card();
        assert_eq!(
            rejected.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT)
        );
        assert_eq!(rejected.review_section, Some(ReviewSection::Blocked));

        db.record_trunk_merge_intent_state(&intent.id, "pending").unwrap();
        let cleared = card();
        assert_eq!(cleared.merge_blocking_state, None);
        assert_eq!(cleared.review_section, Some(ReviewSection::Ready));

        set_pr_fields(&db, &chore_id, "success", "conflicting");
        let _ = card();
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO conflict_resolutions
                 (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, created_at)
             VALUES ('crz_warm', ?1, ?2, ?3, 2143, 'feat', 'main', 'running', '100')",
            rusqlite::params![chore_id, product_id, PR],
        )
        .unwrap();
        drop(conn);
        let resolving = card();
        assert_eq!(
            resolving.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT)
        );
    }

    #[test]
    fn stale_ended_intent_identifies_older_head_and_clears_when_later_check_covers_new_head() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "stale-head");
        let intent = db.record_merge_intent(&chore_id, PR, Some("e004907000")).unwrap();
        db.end_merge_intent(
            &intent.id,
            &crate::MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
                detail: Some("Review before merging: The AFTER patch dropped tests.".to_owned()),
                decided_head_sha: Some("72498e1000".to_owned()),
            },
        )
        .unwrap();

        // Same head: warning still gates even when CI is green.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = '72498e1000', ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
        let same_head = get_chore(&db, &product_id, &chore_id);
        let blocking = same_head.merge_blocking_state.as_ref().expect("same head still blocks");
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(
            blocking.status_line,
            "Review before merging: The AFTER patch dropped tests."
        );

        // Head moved on, no later check covers current head yet: identifies which head it applies to.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'a73b10d540', ci_required_state = 'in_progress' WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
        let moved_uncovered = get_chore(&db, &product_id, &chore_id);
        let blocking = moved_uncovered
            .merge_blocking_state
            .as_ref()
            .expect("uncovered new head still warns");
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert!(
            blocking.status_line.contains("older head 72498e1"),
            "{}",
            blocking.status_line
        );
        assert!(
            blocking.status_line.contains("current head a73b10d"),
            "{}",
            blocking.status_line
        );

        // Later CI success is not bound to this head, so the annotated warning stays.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable', last_reviewed_sha = '2a1fb2d000' WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
        let moved_ci_green = get_chore(&db, &product_id, &chore_id);
        let blocking = moved_ci_green
            .merge_blocking_state
            .as_ref()
            .expect("unbound CI success does not cover a new head");
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert!(
            blocking.status_line.contains("older head 72498e1"),
            "{}",
            blocking.status_line
        );
        assert_eq!(
            moved_ci_green
                .merge_intent
                .as_ref()
                .and_then(|i| i.stale_head_sha.as_deref()),
            Some("72498e1000")
        );

        // Later AI review on current head (even without CI) stops gating/alarming.
        let mut reviewed_task = base_task();
        reviewed_task.ci_required_state = None;
        reviewed_task.last_reviewed_sha = Some("a73b10d540".to_owned());
        reviewed_task.ai_review_state = Some(crate::AI_REVIEW_STATE_REVIEWED_ALL_CLEAR.to_owned());
        let mut intent_val = ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            Some("Review before merging: The AFTER patch dropped tests."),
        );
        intent_val.decided_head_sha = Some("72498e1000".to_owned());
        reviewed_task.merge_intent = Some(intent_val.clone());
        let sig = MergeBlockingSignals {
            pr_head_sha: Some("a73b10d540".to_owned()),
            ..MergeBlockingSignals::default()
        };
        assert_eq!(resolve(&reviewed_task, Some(&sig)), None);

        reviewed_task.ai_review_state = Some(crate::AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS.to_owned());
        assert_eq!(
            resolve(&reviewed_task, Some(&sig)),
            None,
            "reviewed_with_findings on the current head also covers"
        );
    }

    #[test]
    fn ci_success_left_from_previous_head_does_not_cover_new_head() {
        let mut task = base_task();
        task.ci_required_state = Some("success".to_owned());
        task.pr_mergeable_state = Some("mergeable".to_owned());
        let mut intent = ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            Some("Review before merging: The AFTER patch dropped tests."),
        );
        intent.decided_head_sha = Some("aaaaaaa111".to_owned());
        task.merge_intent = Some(intent);
        let sig = MergeBlockingSignals {
            pr_head_sha: Some("bbbbbbb222".to_owned()),
            ..MergeBlockingSignals::default()
        };
        let blocking = resolve(&task, Some(&sig)).expect("stale warning remains");
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert!(
            blocking.status_line.contains("older head aaaaaaa"),
            "{}",
            blocking.status_line
        );
        assert!(
            blocking.status_line.contains("current head bbbbbbb"),
            "{}",
            blocking.status_line
        );
    }

    #[test]
    fn annotate_older_head_detail_rewrites_known_prefixes_and_falls_back() {
        struct Case {
            name: &'static str,
            detail: &'static str,
            expect: &'static str,
        }
        let cases = [
            Case {
                name: "review-before-merging prefix",
                detail: "Review before merging: The AFTER patch dropped tests.",
                expect: "Review before merging (older head 72498e1, current head a73b10d): The AFTER patch dropped tests.",
            },
            Case {
                name: "review-before-merging-again prefix",
                detail: "Review before merging again: Semantic conflict still needs a person.",
                expect: "Review before merging again (older head 72498e1, current head a73b10d): Semantic conflict still needs a person.",
            },
            Case {
                name: "generic fallback",
                detail: "Removed from the merge queue",
                expect: "For older head 72498e1 (current head a73b10d): Removed from the merge queue",
            },
        ];
        for case in cases {
            assert_eq!(
                annotate_older_head_detail(case.detail, "72498e1000", "a73b10d540"),
                case.expect,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn same_head_sha_accepts_prefix_match_and_rejects_short_or_mismatched() {
        struct Case {
            name: &'static str,
            lhs: &'static str,
            rhs: &'static str,
            expect: bool,
        }
        let cases = [
            Case {
                name: "exact",
                lhs: "72498e1000",
                rhs: "72498e1000",
                expect: true,
            },
            Case {
                name: "case-insensitive",
                lhs: "72498E1000",
                rhs: "72498e1000",
                expect: true,
            },
            Case {
                name: "prefix of at least 7",
                lhs: "72498e1",
                rhs: "72498e1000abcd",
                expect: true,
            },
            Case {
                name: "shorter than 7 does not prefix-match",
                lhs: "72498e",
                rhs: "72498e1000",
                expect: false,
            },
            Case {
                name: "mismatched",
                lhs: "72498e1000",
                rhs: "a73b10d540",
                expect: false,
            },
        ];
        for case in cases {
            assert_eq!(same_head_sha(case.lhs, case.rhs), case.expect, "{}", case.name);
        }
    }

    #[test]
    fn stale_ended_intent_lapsed_queue_removal_and_missing_heads() {
        let mut lapsed = base_task();
        let mut intent = ended_intent(
            MERGE_INTENT_LAPSED,
            Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE),
            Some("Removed from the merge queue"),
        );
        intent.decided_head_sha = Some("72498e1000".to_owned());
        lapsed.merge_intent = Some(intent);
        let moved = MergeBlockingSignals {
            pr_head_sha: Some("a73b10d540".to_owned()),
            ..MergeBlockingSignals::default()
        };
        let blocking = resolve(&lapsed, Some(&moved)).expect("lapsed queue removal still surfaces");
        assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(
            blocking.status_line,
            "For older head 72498e1 (current head a73b10d): Removed from the merge queue"
        );

        apply_stale_head_on_intent(&mut lapsed, Some(&moved));
        assert_eq!(
            lapsed.merge_intent.as_ref().and_then(|i| i.stale_head_sha.as_deref()),
            Some("72498e1000")
        );

        let mut missing_current = lapsed.clone();
        apply_stale_head_on_intent(&mut missing_current, Some(&MergeBlockingSignals::default()));
        assert_eq!(
            missing_current
                .merge_intent
                .as_ref()
                .and_then(|i| i.stale_head_sha.as_ref()),
            None,
            "no current head means the engine cannot mark the finding stale"
        );

        let mut missing_decided = base_task();
        missing_decided.merge_intent = Some(ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            Some("Review before merging: The AFTER patch dropped tests."),
        ));
        apply_stale_head_on_intent(&mut missing_decided, Some(&moved));
        assert_eq!(
            missing_decided
                .merge_intent
                .as_ref()
                .and_then(|i| i.stale_head_sha.as_ref()),
            None,
            "no decided head means the engine cannot mark the finding stale"
        );
        let same_head_blocking = resolve(&missing_decided, Some(&moved)).expect("still merge_blocked");
        assert_eq!(same_head_blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(
            same_head_blocking.status_line, "Review before merging: The AFTER patch dropped tests.",
            "missing decided head is not rewritten as an older-head warning"
        );
    }
}
