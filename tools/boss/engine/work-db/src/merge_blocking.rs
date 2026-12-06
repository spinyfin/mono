//! Engine-derived merge-blocking state for PR cards.
//!
//! Reconciles GitHub mergeability (`pr_mergeable_state`), Trunk merge-queue
//! intents (`trunk_merge_intents`), standing merge requests (`merge_intents`),
//! and active conflict resolutions (`conflict_resolutions` / in-progress
//! revisions) into a single plain-language `MergeBlockingState` on `Task`.
//! Clients render it directly without re-deriving from raw engine states.

use std::collections::{HashMap, HashSet};

use boss_protocol::{
    MERGE_BLOCKING_KIND_CONFLICT, MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_MERGE_PAUSED,
    MERGE_BLOCKING_KIND_QUEUE_REJECTED, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI,
    MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED, MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_BLOCKED,
    MERGE_INTENT_REASON_CHANGES_REQUESTED, MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_INTENT_REASON_PARKED,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MERGE_NEXT_ACTOR_BOSS, MERGE_NEXT_ACTOR_HUMAN, MergeBlockingState,
    MergeIntent, Task, TaskKind, TaskStatus,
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

/// Active (queued or running) revision summary for a chain root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveRevisionSummary {
    pub title: String,
    pub status: String,
}

/// Per-task signals loaded from side tables in batch.
#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct MergeBlockingSignals {
    pub pr_head_sha: Option<String>,
    pub trunk_intent: Option<TrunkIntentSummary>,
    #[builder(default)]
    pub has_active_conflict_resolution: bool,
    #[builder(default)]
    pub has_finished_conflict_resolution: bool,
    pub stopped_conflict_reason: Option<String>,
    #[builder(default)]
    pub has_github_ci_eviction: bool,
    #[builder(default)]
    pub has_github_conflict_eviction: bool,
    pub active_revision: Option<ActiveRevisionSummary>,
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

    let mut signals = match load_signals(conn, &candidates) {
        Ok(signals) => signals,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to attach merge_blocking_state; ignoring");
            return;
        }
    };

    attach_active_revisions(tasks, &mut signals);

    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if task.kind == TaskKind::Revision || task.status.is_terminal() || task.pr_url.is_none() {
            task.merge_blocking_state = None;
            continue;
        }
        let sig = signals.get(&task.id);
        let current_head = sig.and_then(|s| s.pr_head_sha.as_deref());
        if let Some(intent) = task.merge_intent.as_ref()
            && !intent.is_active()
            && !ended_intent_applies_to_current_state(task, intent, current_head)
        {
            task.merge_intent = None;
        }
        task.merge_blocking_state = resolve(task, sig).map(Box::new);
        apply_stale_head_on_intent(task, sig);
    }
}

fn attach_active_revisions(tasks: &[Task], signals: &mut HashMap<String, MergeBlockingSignals>) {
    let mut parent_lookup: HashMap<&str, (&TaskKind, Option<&str>)> = HashMap::new();
    for t in tasks {
        parent_lookup.insert(t.id.as_str(), (&t.kind, t.parent_task_id.as_deref()));
    }
    let walk_to_root = |start: &str| -> Option<String> {
        let mut cur = start;
        for _ in 0..20 {
            let (kind, parent_id) = parent_lookup.get(cur)?;
            if **kind != TaskKind::Revision {
                return Some(cur.to_owned());
            }
            cur = (*parent_id)?;
        }
        None
    };

    for rev in tasks {
        if rev.kind != TaskKind::Revision || !rev.status.can_still_change_pr() || rev.status == TaskStatus::Blocked {
            continue;
        }
        let Some(root_id) = walk_to_root(&rev.id) else {
            continue;
        };
        let status_label = match rev.status {
            TaskStatus::Todo => "queued",
            TaskStatus::Active => "running",
            _ => "pending",
        };
        let entry = signals.entry(root_id).or_default();
        let replace = entry
            .active_revision
            .as_ref()
            .is_none_or(|existing| existing.status == "queued" && status_label == "running");
        if replace {
            entry.active_revision = Some(ActiveRevisionSummary {
                title: rev.name.clone(),
                status: status_label.to_owned(),
            });
        }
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
    //    by a newer terminal attempt on the same PR. Successful repairs of
    //    the current head stay in progress until the standing merge request
    //    is retried; a push alone does not clear a queue eviction. Plus stopped conflict
    //    remediation (`failed` or non-superseded `abandoned`) on the latest
    //    actionable attempt for the PR.
    let conflict_sql = format!(
        "SELECT cr.work_item_id, cr.pr_url
         FROM conflict_resolutions cr
         LEFT JOIN tasks rt ON rt.id = cr.revision_task_id
         WHERE cr.work_item_id IN ({placeholders})
           AND cr.status IN ('pending', 'running')
           AND (cr.revision_task_id IS NULL
                OR (rt.deleted_at IS NULL AND rt.archived_at IS NULL
                    AND rt.status IN ('todo', 'active', 'in_review')))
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

    // A finished repair owns only its dequeue episode and the engine's
    // subsequent head chain, until the standing request is resubmitted.
    let finished_sql = format!(
        "SELECT cr.work_item_id, cr.pr_url, mi.created_at,
                COALESCE(cr.head_sha_after, cr.head_sha_before), root.pr_head_sha
         FROM conflict_resolutions cr
         JOIN merge_intents mi ON mi.work_item_id = cr.work_item_id AND mi.pr_url = cr.pr_url
         JOIN tasks root ON root.id = mi.work_item_id
         LEFT JOIN tasks rt ON rt.id = cr.revision_task_id
         WHERE cr.work_item_id IN ({placeholders}) AND cr.status = 'succeeded'
           AND mi.status = 'active'
           AND (mi.last_dequeue_at IS NULL OR
                (cr.finished_at IS NOT NULL AND CAST(cr.finished_at AS INTEGER) >= mi.last_dequeue_at))
           AND (cr.revision_task_id IS NULL OR (rt.deleted_at IS NULL AND rt.archived_at IS NULL
                AND rt.status IN ('todo', 'active', 'in_review', 'done')))
           AND NOT EXISTS (SELECT 1 FROM conflict_resolutions newer
                WHERE newer.work_item_id = cr.work_item_id AND newer.pr_url = cr.pr_url
                  AND newer.event_source NOT IN ('speculative_predicted', 'ci_merge_rebase')
                  AND newer.deferral_end_reason IS NULL
                  AND newer.status IN ('failed', 'abandoned')
                  AND (CAST(newer.created_at AS INTEGER) > CAST(cr.created_at AS INTEGER)
                       OR (newer.created_at = cr.created_at AND newer.rowid > cr.rowid)))"
    );
    let mut stmt = conn.prepare(&finished_sql)?;
    let rows = stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    for row in rows {
        let (id, pr, requested, repaired, current) = row?;
        if pr_by_id.get(id.as_str()).copied() == Some(pr.as_str())
            && crate::WorkDb::merge_intent_head_chain_on(
                conn,
                &id,
                &requested,
                repaired.as_deref(),
                current.as_deref(),
            )?
            .is_some()
        {
            result.entry(id).or_default().has_finished_conflict_resolution = true;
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
                       AND rt.status IN ('todo', 'active', 'in_review', 'done')
                       AND (cr.status != 'failed' OR rt.id IS NOT cr.revision_task_id
                            OR EXISTS (
                                SELECT 1 FROM work_executions restart
                                 WHERE restart.work_item_id = rt.id
                                   AND restart.kind = 'revision_implementation'
                                   AND CAST(restart.created_at AS INTEGER) > CAST(cr.finished_at AS INTEGER)))
                       AND (EXISTS (
                                SELECT 1 FROM work_executions we
                                 WHERE we.work_item_id = rt.id
                                   AND we.kind = 'revision_implementation'
                                   AND we.status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')
                            )
                            OR (rt.status = 'todo' AND rt.autostart != 0)
                            OR (rt.status IN ('active', 'in_review', 'done') AND EXISTS (
                                SELECT 1 FROM work_executions we
                                JOIN merge_intents mi ON mi.work_item_id = cr.work_item_id
                                JOIN tasks root ON root.id = mi.work_item_id
                                WHERE we.work_item_id = rt.id AND we.kind = 'revision_implementation'
                                  AND we.status = 'completed' AND we.pr_head_after = root.pr_head_sha
                                  AND mi.status = 'active' AND mi.pr_url = cr.pr_url
                                  AND (root.merge_queue_state IS NULL OR root.merge_queue_state = 'resolving_conflicts')
                                  AND (mi.last_dequeue_at IS NULL OR
                                       CAST(we.finished_at AS INTEGER) >= mi.last_dequeue_at))))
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
                            | crate::CONFLICT_RESTART_ORPHAN_REASON
                            | "superseded_by_newer_attempt"
                            | "retry_abandoned_still_conflicting"
                    )
                ));
        if has_newer_revision {
            // A replacement revision owns the repair even when the original
            // attempt ended. Queue eviction need not block the parent task.
            result.entry(work_item_id).or_default().has_active_conflict_resolution = true;
        } else if is_stopped {
            let entry = result.entry(work_item_id).or_default();
            if !entry.has_active_conflict_resolution {
                entry.stopped_conflict_reason = Some(failure_reason.unwrap_or_default());
            }
        }
    }

    // 3. Current PR head SHA plus GitHub merge-queue dequeue cause, stored on
    //    the task independently of a Boss standing request and still mirrored
    //    on an active merge_intents row (`failed_checks` via
    //    last_dequeue_reason or fix_owed_since; `merge_conflict` via
    //    last_dequeue_reason).
    let has_dequeue_reason = table_has_column(conn, "tasks", "github_dequeue_reason")?;
    let has_dequeue_head = table_has_column(conn, "tasks", "github_dequeue_head_sha")?;
    let task_sql = match (has_dequeue_reason, has_dequeue_head) {
        (true, true) => format!(
            "SELECT id, NULLIF(TRIM(pr_head_sha), ''), github_dequeue_pr_url, github_dequeue_reason, NULLIF(TRIM(github_dequeue_head_sha), '')
             FROM tasks WHERE id IN ({placeholders})"
        ),
        (true, false) => format!(
            "SELECT id, NULLIF(TRIM(pr_head_sha), ''), github_dequeue_pr_url, github_dequeue_reason, NULL
             FROM tasks WHERE id IN ({placeholders})"
        ),
        (false, _) => format!(
            "SELECT id, NULLIF(TRIM(pr_head_sha), ''), NULL, NULL, NULL
             FROM tasks WHERE id IN ({placeholders})"
        ),
    };
    let mut stmt = conn.prepare(&task_sql)?;
    let task_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?)?;
    for (id, pr_head_sha, pr_url, dequeue_reason, dequeue_head_sha) in task_rows {
        let entry = result.entry(id.clone()).or_default();
        entry.pr_head_sha = pr_head_sha.clone();
        if let Some(reason) = dequeue_reason.as_deref()
            && pr_by_id.get(id.as_str()).copied() == pr_url.as_deref()
            && (!github_dequeue_is(Some(reason), GITHUB_DEQUEUE_FAILED_CHECKS)
                || dequeue_head_sha.is_none()
                || pr_head_sha.is_none()
                || dequeue_head_sha == pr_head_sha)
        {
            apply_github_dequeue_reason(entry, Some(reason), None);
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

/// Whether an ended `MergeIntent` still describes the current PR head's state.
///
/// CI-fix-budget-exhausted pauses describe failing required checks at a
/// specific head:
/// - PR-branch CI budget blocks require `ci_required_state == "fail"` (never
///   `"success"` or `"in_progress"`) and, when both heads are known,
///   `decided_head_sha == current_head` (legacy rows without `decided_head_sha`
///   require an explicit `"fail"` state). Queue provenance is the intent's
///   `queue_ci_budget_exhausted` reason (or the legacy `no_decision` + queue
///   detail match), never the task's `blocked: ci_failure_exhausted` scalar,
///   which ordinary branch-CI exhaustion also records.
/// - Merge-queue CI budget declines apply only while the PR remains on the
///   dequeued `decided_head_sha`; once a new head is pushed, either its checks
///   pass/run (clearing the stale block) or its checks fail (advancing the
///   block to a branch-CI budget block on the new head).
pub(crate) fn ended_intent_applies_to_current_state(
    task: &Task,
    intent: &MergeIntent,
    current_head: Option<&str>,
) -> bool {
    let current_head = current_head.map(str::trim).filter(|s| !s.is_empty());
    let decided_head = intent
        .decided_head_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if intent.is_branch_ci_budget_exhausted() {
        if task.ci_required_state.as_deref() == Some("in_progress") {
            return false;
        }
        if task.ci_required_state.as_deref() == Some("success") {
            return false;
        }
        if let (Some(decided), Some(head)) = (decided_head, current_head)
            && decided != head
        {
            return false;
        }
        if decided_head.is_none() && task.ci_required_state.as_deref() != Some("fail") {
            return false;
        }
        return true;
    }
    if intent.is_queue_ci_budget_exhausted() {
        if let (Some(decided), Some(head)) = (decided_head, current_head)
            && decided != head
        {
            return false;
        }
        return true;
    }
    true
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
        || ((has_active_conflict_resolution
            || (!live_github_submission && signals.is_some_and(|s| s.has_finished_conflict_resolution)))
            && (is_pr_conflicting || is_conflict_blocked || is_trunk_conflict || has_github_conflict_eviction))
        || (is_conflict_blocked
            && stopped_conflict_reason.is_none()
            && task.has_in_progress_revision
            && !task.in_revision_blocked_only);
    if is_resolving_conflict {
        if !live_github_submission
            && !has_active_conflict_resolution
            && signals.is_some_and(|s| s.has_finished_conflict_resolution)
            && task.pr_mergeable_state.as_deref() == Some("mergeable")
            && !is_conflict_blocked
            && task.merge_queue_state.as_deref() != Some(RESOLVING_MERGE_CONFLICT)
        {
            return Some(waiting_after_conflict(task));
        }
        let standing_request = has_active_trunk_intent
            || task
                .merge_intent
                .as_ref()
                .is_some_and(|i| i.status == MERGE_INTENT_ACTIVE)
            || task.merge_queue_state.as_deref() == Some(RESOLVING_MERGE_CONFLICT);
        return Some(resolving_conflict(standing_request));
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
                        "Your action: check the merge queue submission failure and merge again.",
                    ));
                }
                _ => {}
            }
        } else if trunk.status == "base_branch_mismatch" {
            return Some(queue_rejected(
                "Merge queue rejected: pull request targets the wrong branch",
                "The merge queue rejected this pull request because its base branch does not match the queue target.",
                "Your action: retarget the pull request to the queue's base branch, then merge again.",
            ));
        } else if trunk.status == "exhausted" {
            return Some(queue_rejected(
                "Merge queue rejected; automatic retries exhausted",
                "The merge queue rejected this pull request and automatic retries are exhausted.",
                "Your action: check why the merge queue rejected this pull request, then merge again.",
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
    // When Boss is actively working on the next step (e.g. a findings
    // revision or re-review is queued/running), project `merge_paused` with
    // `next_actor = "boss"`; otherwise project `merge_blocked` with
    // `next_actor = "human"`.
    let current_head = signals.and_then(|s| s.pr_head_sha.as_deref());
    if let Some(intent) = task.merge_intent.as_ref()
        && matches!(
            intent.status.as_str(),
            MERGE_INTENT_NEEDS_REVIEW | MERGE_INTENT_LAPSED | MERGE_INTENT_INVALIDATED
        )
        && ended_intent_applies_to_current_state(task, intent, current_head)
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
        let suppress_stale_intent = current_head.is_some() && ended_intent_suppressed(task, intent, current_head);
        let older_head = match (decided_head, current_head) {
            (Some(decided), Some(current)) if !same_head_sha(decided, current) && !suppress_stale_intent => {
                Some((decided, current))
            }
            _ => None,
        };
        if !suppress_stale_intent {
            let mut state = resolve_ended_merge_intent(task, intent, signals.and_then(|s| s.active_revision.as_ref()));
            if let Some((decided, current)) = older_head {
                state.status_line = annotate_older_head_detail(&state.status_line, decided, current);
                state.tooltip = match state.next_step.as_deref() {
                    Some(next_step) => format!("{}\n{next_step}", state.status_line),
                    None => state.status_line.clone(),
                };
            }
            return Some(state);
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

fn resolve_ended_merge_intent(
    task: &Task,
    intent: &boss_protocol::MergeIntent,
    active_rev: Option<&ActiveRevisionSummary>,
) -> MergeBlockingState {
    if intent.status != MERGE_INTENT_NEEDS_REVIEW {
        let has_active_revision = task.has_in_progress_revision && !task.in_revision_blocked_only;
        let is_findings_revision = has_active_revision
            && (task.ai_review_state.as_deref() == Some("reviewed_with_findings")
                || task
                    .ai_review_badge
                    .as_ref()
                    .and_then(|b| b.findings_revision_title.as_ref())
                    .is_some());
        let is_rereview_pending = task.ai_reviewing
            || matches!(task.ai_review_state.as_deref(), Some("reviewing" | "review_queued"))
            || task.review_blocked_category.as_deref() == Some("review_readmission_pending");

        if is_findings_revision {
            let badge = task.ai_review_badge.as_ref();
            let rev_title = badge
                .and_then(|b| b.findings_revision_title.as_deref())
                .or_else(|| active_rev.map(|r| r.title.as_str()))
                .unwrap_or("the findings revision");
            let rev_status = badge
                .and_then(|b| b.findings_revision_status.as_deref())
                .or_else(|| active_rev.map(|r| r.status.as_str()))
                .unwrap_or("running");
            let findings_phrase = match badge.and_then(|b| b.finding_count) {
                Some(1) => "1 finding".to_owned(),
                Some(n) => format!("{n} findings"),
                None => "review findings".to_owned(),
            };
            let status_line =
                "Merge request paused: the automatic review asked for changes after the merge was requested."
                    .to_owned();
            let next_step = format!(
                "Nothing for you to do yet: {rev_title} is fixing {findings_phrase} ({rev_status}); it will be re-reviewed, then request the merge again."
            );
            return MergeBlockingState {
                kind: MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned(),
                badge_label: "Merge paused".to_owned(),
                tooltip: format!("{status_line}\n{next_step}"),
                status_line,
                next_actor: Some(MERGE_NEXT_ACTOR_BOSS.to_owned()),
                next_step: Some(next_step),
                popover_title: Some("Merge paused: fixing review findings".to_owned()),
            };
        }

        if is_rereview_pending && !has_active_revision {
            let state_word = if task.ai_reviewing || task.ai_review_state.as_deref() == Some("reviewing") {
                "running"
            } else {
                "queued"
            };
            let status_line = "Merge request paused: waiting for AI re-review on the updated pull request.".to_owned();
            let next_step = format!(
                "Nothing for you to do yet: AI review is {state_word}; wait for it to finish, then request the merge again."
            );
            return MergeBlockingState {
                kind: MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned(),
                badge_label: "Merge paused".to_owned(),
                tooltip: format!("{status_line}\n{next_step}"),
                status_line,
                next_actor: Some(MERGE_NEXT_ACTOR_BOSS.to_owned()),
                next_step: Some(next_step),
                popover_title: Some("Merge paused: re-review pending".to_owned()),
            };
        }

        if has_active_revision {
            let rev_title = active_rev.map(|r| r.title.as_str()).unwrap_or("A revision");
            let rev_status = active_rev.map(|r| r.status.as_str()).unwrap_or("running");
            let status_line = "Merge request paused: a revision started after the merge was requested.".to_owned();
            let next_step = format!(
                "Nothing for you to do yet: {rev_title} is {rev_status}; it will be re-reviewed, then request the merge again."
            );
            return MergeBlockingState {
                kind: MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned(),
                badge_label: "Merge paused".to_owned(),
                tooltip: format!("{status_line}\n{next_step}"),
                status_line,
                next_actor: Some(MERGE_NEXT_ACTOR_BOSS.to_owned()),
                next_step: Some(next_step),
                popover_title: Some("Merge paused: revision in progress".to_owned()),
            };
        }
    }

    let (popover_title, status_line, next_step) = if intent.status == MERGE_INTENT_NEEDS_REVIEW {
        (
            "Merge blocked: review needed",
            intent
                .detail
                .clone()
                .unwrap_or_else(|| "Review before merging".to_owned()),
            "Your action: review the changes above, then merge again.".to_owned(),
        )
    } else {
        match intent.reason.as_deref() {
            Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE) => (
                "Merge blocked",
                intent
                    .detail
                    .clone()
                    .unwrap_or_else(|| "Removed from the merge queue.".to_owned()),
                "Your action: check why it was removed from the merge queue, then merge again.".to_owned(),
            ),
            Some(MERGE_INTENT_REASON_PARKED) => (
                "Merge blocked",
                "Merge request ended: this item was parked.".to_owned(),
                "Your action: unpark this item and merge again when it is ready.".to_owned(),
            ),
            Some(MERGE_INTENT_REASON_CHANGES_REQUESTED) => (
                "Merge blocked",
                "Merge request ended: a reviewer requested changes.".to_owned(),
                "Your action: address the requested changes, then merge again.".to_owned(),
            ),
            Some(MERGE_INTENT_REASON_BLOCKED) => (
                "Merge blocked",
                "Merge request ended: this item became blocked on something an automatic fix does not handle."
                    .to_owned(),
                "Your action: unblock this item, then merge again.".to_owned(),
            ),
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION) => {
                let summary = if task.ai_review_state.as_deref() == Some("reviewed_with_findings")
                    || intent.detail.as_deref().is_some_and(|d| d.contains("automatic review"))
                {
                    "Merge request ended: the automatic review asked for changes after the merge was requested."
                } else {
                    "Merge request ended: a revision ran after the merge was requested."
                };
                (
                    "Merge blocked",
                    summary.to_owned(),
                    "Your action: review the result, then merge again.".to_owned(),
                )
            }
            _ => (
                "Merge blocked",
                intent
                    .detail
                    .clone()
                    .unwrap_or_else(|| "Merge request needs attention.".to_owned()),
                "Your action: review the pull request and merge again.".to_owned(),
            ),
        }
    };

    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
        badge_label: "Merge blocked".to_owned(),
        tooltip: format!("{status_line}\n{next_step}"),
        status_line,
        next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some(next_step),
        popover_title: Some(popover_title.to_owned()),
    }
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
        next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: resolve the merge conflict manually, then merge again.".to_owned()),
        popover_title: None,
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

/// True when an ended merge intent belongs to an older PR head and a later AI
/// review already covers the current head.
///
/// When `current_head` is supplied (inside `merge_blocking::resolve`), it
/// compares `decided_head_sha` directly against `current_head`. When omitted
/// (on a projected `Task` in `merge_popover::resolve`), it checks whether
/// `last_reviewed_sha` is a newer head covered by a current AI review.
pub(crate) fn ended_intent_suppressed(
    task: &Task,
    intent: &boss_protocol::MergeIntent,
    current_head: Option<&str>,
) -> bool {
    if intent.is_active()
        || !matches!(
            intent.status.as_str(),
            MERGE_INTENT_NEEDS_REVIEW | MERGE_INTENT_LAPSED | MERGE_INTENT_INVALIDATED
        )
    {
        return false;
    }
    let Some(decided) = intent
        .decided_head_sha
        .as_deref()
        .or(intent.stale_head_sha.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    match current_head.map(str::trim).filter(|s| !s.is_empty()) {
        Some(current) => !same_head_sha(decided, current) && later_check_covers_current_head(task, current),
        None => task
            .last_reviewed_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|reviewed| {
                !same_head_sha(decided, reviewed) && later_check_covers_current_head(task, reviewed)
            }),
    }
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

fn waiting_after_conflict(task: &Task) -> MergeBlockingState {
    let revision_in_flight = task.has_in_progress_revision && !task.in_revision_blocked_only;
    let review_in_flight =
        task.ai_reviewing || matches!(task.ai_review_state.as_deref(), Some("reviewing" | "review_queued"));
    let repair_in_flight = revision_in_flight || review_in_flight;
    let human_gate = if task.ci_required_state.as_deref() == Some("fail") && !revision_in_flight {
        Some((
            "required checks failed",
            "Fix the failed required checks, then review the pull request.",
        ))
    } else if repair_in_flight {
        None
    } else if task.ai_review_state.as_deref() == Some("reviewed_with_findings") {
        Some((
            "review findings need attention",
            "Resolve the review findings, then request another review.",
        ))
    } else if task.ai_review_state.as_deref() == Some("not_reviewed") {
        Some(("review needed", "Request a review of the repaired pull request."))
    } else if task.has_in_progress_revision {
        Some(("repair is blocked", "Resolve the blocked repair before merging."))
    } else if task.status == TaskStatus::Blocked
        || task.blocked_reason.is_some()
        || (!matches!(task.ci_required_state.as_deref(), None | Some("in_progress"))
            && !crate::review_section::would_be_ready_without_queue_rejection(task))
    {
        Some((
            "pull request needs attention",
            "Resolve the remaining readiness gates before merging.",
        ))
    } else {
        None
    };
    if let Some((gate, action)) = human_gate {
        let status = format!("Merge blocked: {gate}");
        return MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
            badge_label: "Merge blocked".to_owned(),
            status_line: status.clone(),
            tooltip: status,
            next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
            next_step: Some(format!("Your action: {action}")),
            popover_title: None,
        };
    }
    let status = if repair_in_flight {
        "Merge requested: waiting for repair review"
    } else if matches!(task.ci_required_state.as_deref(), None | Some("in_progress")) {
        "Merge requested: waiting for required checks"
    } else {
        "Merge requested: checking the repaired pull request"
    };
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned(),
        badge_label: "Merge requested".to_owned(),
        status_line: status.to_owned(),
        tooltip: status.to_owned(),
        next_actor: Some(MERGE_NEXT_ACTOR_BOSS.to_owned()),
        next_step: Some("Boss will request the merge again when the repaired pull request is ready.".to_owned()),
        popover_title: None,
    }
}

fn resolving_conflict(standing_request: bool) -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned(),
        badge_label: "Resolving conflict".to_owned(),
        status_line: "Resolving merge conflict".to_owned(),
        tooltip: "Boss is handling this merge conflict automatically.".to_owned(),
        next_actor: Some(MERGE_NEXT_ACTOR_BOSS.to_owned()),
        next_step: Some(if standing_request {
            "Nothing for you to do: Boss will retry the merge after the automatic resolution passes checks and review."
        } else {
            "Boss is resolving the conflict automatically."
        }.to_owned()),
        popover_title: None,
    }
}

fn conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict".to_owned(),
        status_line: "Pull request has merge conflicts".to_owned(),
        tooltip: "This pull request has merge conflicts with its base branch.".to_owned(),
        next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: resolve the merge conflict, then merge again.".to_owned()),
        popover_title: None,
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
        next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: request a merge when you are ready for Boss to resolve conflicts.".to_owned()),
        popover_title: None,
    }
}

fn queue_rejected(status_line: &str, tooltip: &str, next_step: &str) -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED.to_owned(),
        badge_label: "Queue rejected".to_owned(),
        status_line: status_line.to_owned(),
        tooltip: tooltip.to_owned(),
        next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some(next_step.to_owned()),
        popover_title: None,
    }
}

fn queue_rejected_conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT.to_owned(),
        badge_label: "Queue rejected: conflict".to_owned(),
        status_line: "Merge queue rejected due to a merge conflict".to_owned(),
        tooltip: "The merge queue rejected this pull request because of a merge conflict.".to_owned(),
        next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: resolve the merge conflict, then merge again.".to_owned()),
        popover_title: None,
    }
}

fn queue_rejected_ci() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI.to_owned(),
        badge_label: "Queue rejected: CI".to_owned(),
        status_line: "Merge queue rejected due to failing checks".to_owned(),
        tooltip: "The merge queue evicted this pull request because required checks failed.".to_owned(),
        next_actor: Some(MERGE_NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: fix the failing checks and merge again.".to_owned()),
        popover_title: None,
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
        MERGE_INTENT_LAPSED, MERGE_INTENT_REASON_ATTEMPT_ENDED, ReviewSection, TaskStatus, WorkItemPatch,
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
        mark_head_reviewed_clean_at(db, work_item_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    }

    fn mark_head_reviewed_clean_at(db: &WorkDb, work_item_id: &str, head: &str) {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
                rusqlite::params![work_item_id, head],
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
                head_sha: Some(head.to_owned()),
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
        load_signals(&db.connect().unwrap(), &[(&chore_id, PR)]).unwrap();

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
        assert_eq!(
            blocking.next_step.as_deref(),
            Some("Boss is resolving the conflict automatically.")
        );
        let popover = item.merge_popover_status.as_ref().unwrap();
        assert_eq!(popover.summary, "Merge: resolving conflicts");
        assert!(!popover.detail.contains("Your action"));
        let boss_protocol::WorkItem::Chore(single) = db.get_work_item(&chore_id).unwrap() else {
            panic!("expected a chore");
        };
        assert_eq!(single.merge_popover_status, item.merge_popover_status);
    }

    #[test]
    fn conflict_eviction_tracks_automatic_revision_through_retry_and_failure() {
        use crate::board_caches::BoardCaches;
        use crate::board_projection::CachedProjection;
        use crate::{ConflictResolutionInsertInput, FakePrStateChecker, PrOpenState};
        use boss_metrics::population_timing::PopulationTrace;
        use boss_protocol::CreateRevisionInput;

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "conflict-revision-transition");
        db.record_merge_intent(&chore_id, PR, Some("old-head")).unwrap();
        db.connect().unwrap().execute(
            "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE work_item_id = ?1",
            [&chore_id]).unwrap();
        db.note_merge_intent_left_queue_at_head(
            &chore_id,
            PR,
            "merge_conflict",
            crate::now_string().parse::<i64>().unwrap() - 10,
            Some("old-head"),
        )
        .unwrap();
        let attempt = db
            .insert_conflict_resolution(ConflictResolutionInsertInput {
                product_id: product_id.clone(),
                work_item_id: chore_id.clone(),
                pr_url: PR.to_owned(),
                pr_number: 2143,
                head_branch: "feature".to_owned(),
                base_branch: "main".to_owned(),
                base_sha_at_trigger: Some("base".to_owned()),
                head_sha_before: Some("old-head".to_owned()),
            })
            .unwrap()
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore_id)
                    .description("Repair the branch")
                    .created_via(format!("merge-conflict:{}", attempt.id))
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
            .unwrap();

        let mut model: Option<CachedProjection> = None;
        for (attempt_status, revision_status, expected) in [
            ("pending", "todo", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            ("running", "active", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            ("running", "in_review", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            ("succeeded", "in_review", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            ("succeeded", "done", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            ("failed", "blocked", MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
            ("abandoned", "blocked", MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
        ] {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE conflict_resolutions SET status = ?2, finished_at = strftime('%s','now'), head_sha_after = 'new-head' WHERE id = ?1",
                rusqlite::params![attempt.id, attempt_status],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = ?2 WHERE id = ?1",
                rusqlite::params![revision.id, revision_status],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET pr_head_sha = 'new-head' WHERE id = ?1", [&chore_id])
                .unwrap();
            drop(conn);

            let (incremental, _) = db
                .refresh_board_projection(
                    &product_id,
                    &mut model,
                    &mut PopulationTrace::disabled(),
                    &BoardCaches::default(),
                    100,
                )
                .unwrap();
            assert_eq!(
                serde_json::to_value(&incremental).unwrap(),
                serde_json::to_value(db.get_work_tree_at(&product_id, 100).unwrap()).unwrap(),
                "{attempt_status}/{revision_status}: incremental board must match full rebuild"
            );
            let card = incremental.chores.iter().find(|c| c.id == chore_id).unwrap();
            let state = card.merge_blocking_state.as_ref().unwrap();
            assert_eq!(state.kind, expected, "{attempt_status}/{revision_status}");
            let resolving = expected == MERGE_BLOCKING_KIND_RESOLVING_CONFLICT;
            assert_eq!(
                state.next_actor.as_deref(),
                Some(if resolving {
                    MERGE_NEXT_ACTOR_BOSS
                } else {
                    MERGE_NEXT_ACTOR_HUMAN
                })
            );
            if resolving {
                assert!(state.tooltip.contains("automatically"));
                assert!(state.next_step.as_deref().unwrap().contains("retry the merge"));
            }
        }
    }

    #[test]
    fn replacement_conflict_revision_owns_eviction_without_blocking_parent() {
        use crate::{FakePrStateChecker, PrOpenState};
        use boss_protocol::CreateRevisionInput;

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "replacement-conflict");
        db.record_merge_intent(&chore_id, PR, Some("head")).unwrap();
        db.connect().unwrap().execute(
            "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE work_item_id = ?1",
            [&chore_id]).unwrap();
        db.note_merge_intent_left_queue_at_head(
            &chore_id,
            PR,
            "merge_conflict",
            crate::now_string().parse::<i64>().unwrap() - 10,
            None,
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO conflict_resolutions
             (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, created_at)
             VALUES ('crz_stopped', ?1, ?2, ?3, 2143, 'feat', 'main', 'failed', '100')",
                rusqlite::params![chore_id, product_id, PR],
            )
            .unwrap();
        assert_eq!(
            get_chore(&db, &product_id, &chore_id)
                .merge_blocking_state
                .unwrap()
                .kind,
            MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT
        );
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore_id)
                    .description("Retry branch repair")
                    .created_via("merge-conflict:crz_stopped")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        for status in ["todo", "active", "completed", "in_review", "done", "blocked"] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = ?2, autostart = 1 WHERE id = ?1",
                    rusqlite::params![revision.id, if status == "completed" { "active" } else { status }],
                )
                .unwrap();
            if status == "active" {
                db.create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&revision.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap();
            }
            if status == "completed" {
                db.connect()
                    .unwrap()
                    .execute("UPDATE tasks SET pr_head_sha = 'head' WHERE id = ?1", [&chore_id])
                    .unwrap();
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status = 'completed', pr_head_after = 'head',
                     finished_at = strftime('%s','now') WHERE work_item_id = ?1",
                        [&revision.id],
                    )
                    .unwrap();
            }
            let card = get_chore(&db, &product_id, &chore_id);
            assert_eq!(card.blocked_reason, None);
            assert_eq!(
                card.merge_blocking_state.unwrap().kind,
                if status == "blocked" {
                    MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT
                } else {
                    MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
                },
                "{status}"
            );
        }
    }

    #[test]
    fn failed_repairs_own_revision_requires_execution_after_failure() {
        use crate::{FakePrStateChecker, PrOpenState};
        use boss_protocol::CreateRevisionInput;

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "failed-own-revision");
        db.record_merge_intent(&chore_id, PR, Some("head")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = '50' WHERE work_item_id = ?1",
                [&chore_id],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "merge_conflict", 90, Some("head"))
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore_id)
                    .description("Repair branch conflicts")
                    .created_via("merge-conflict:crz_failed_own")
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET created_at = '199', status = 'completed',
                 pr_head_after = 'head', finished_at = '210' WHERE work_item_id = ?1",
                [&revision.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'head', merge_queue_state = NULL WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO conflict_resolutions
             (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch,
              revision_task_id, status, created_at, finished_at, failure_reason)
             VALUES ('crz_failed_own', ?1, ?2, ?3, 2143, 'feat', 'main', ?4,
                     'failed', '100', '200', 'repair_failed')",
                rusqlite::params![chore_id, product_id, PR, revision.id],
            )
            .unwrap();
        for revision_status in ["todo", "active", "in_review", "done"] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = ?2, autostart = 1 WHERE id = ?1",
                    rusqlite::params![revision.id, revision_status],
                )
                .unwrap();
            for execution_status in ["running", "completed"] {
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status = ?2, pr_head_after = 'head',
                     finished_at = '210' WHERE id = ?1",
                        rusqlite::params![execution.id, execution_status],
                    )
                    .unwrap();
                for attempt_status in ["failed", "abandoned"] {
                    db.connect()
                        .unwrap()
                        .execute(
                            "UPDATE conflict_resolutions SET status = ?1,
                         failure_reason = 'pr_mergeable_attempt_stale' WHERE id = 'crz_failed_own'",
                            [attempt_status],
                        )
                        .unwrap();
                    for created_at in ["199", "200", "201"] {
                        db.connect()
                            .unwrap()
                            .execute(
                                "UPDATE work_executions SET created_at = ?2 WHERE id = ?1",
                                rusqlite::params![execution.id, created_at],
                            )
                            .unwrap();
                        let state = get_chore(&db, &product_id, &chore_id).merge_blocking_state.unwrap();
                        let restarted = created_at == "201";
                        assert_eq!(
                            state.kind,
                            if attempt_status == "failed" && !restarted {
                                MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT
                            } else {
                                MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
                            },
                            "{attempt_status}/{revision_status}/{execution_status}/{created_at}"
                        );
                        if attempt_status == "failed" && !restarted {
                            assert_eq!(state.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_HUMAN));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn successful_conflict_repair_requires_current_head_and_standing_request() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "repaired-conflict");
        db.note_merge_intent_left_queue_at_head(
            &chore_id,
            PR,
            "merge_conflict",
            crate::now_string().parse::<i64>().unwrap() - 10,
            None,
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO conflict_resolutions
                 (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch,
                  status, head_sha_after, created_at, finished_at)
                 VALUES ('crz_repaired', ?1, ?2, ?3, 2143, 'feat', 'main', 'succeeded', 'repaired-head', strftime('%s','now'), strftime('%s','now'))",
                rusqlite::params![chore_id, product_id, PR],
            )
            .unwrap();
        let kind = || {
            get_chore(&db, &product_id, &chore_id)
                .merge_blocking_state
                .map(|s| s.kind)
        };
        let rejected = Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT.to_owned());
        assert_eq!(kind(), rejected, "no request means no automatic merge retry");

        db.record_merge_intent(&chore_id, PR, Some("repaired-head")).unwrap();
        db.connect().unwrap().execute(
            "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE work_item_id = ?1",
            [&chore_id]).unwrap();
        db.note_merge_intent_left_queue_at_head(
            &chore_id,
            PR,
            "merge_conflict",
            crate::now_string().parse::<i64>().unwrap() - 10,
            None,
        )
        .unwrap();
        assert_eq!(
            kind(),
            rejected,
            "a repair of a different head cannot own this conflict"
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'repaired-head' WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
        assert_eq!(kind(), Some(MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned()));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET finished_at = NULL WHERE id = 'crz_repaired'",
                [],
            )
            .unwrap();
        assert_eq!(
            kind(),
            rejected,
            "a repair without a finish timestamp cannot own the dequeue"
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET finished_at = strftime('%s','now') WHERE id = 'crz_repaired'",
                [],
            )
            .unwrap();

        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO ci_remediations
             (id, product_id, work_item_id, pr_url, pr_number, head_branch, head_sha_at_trigger,
              head_sha_after, attempt_kind, consumes_budget, failed_checks, status, created_at, finished_at)
             VALUES ('ci_after_conflict', ?1, ?2, ?3, 2143, 'feat', 'repaired-head',
                     'ci-head', 'fix', 1, '[]', 'succeeded', strftime('%s','now'), strftime('%s','now'))",
                rusqlite::params![product_id, chore_id, PR],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_head_sha = 'ci-head' WHERE id = ?1", [&chore_id])
            .unwrap();
        assert_eq!(
            kind(),
            Some(MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned()),
            "a later automatic CI fix continues the conflict repair's head chain"
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'unrelated-head' WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
        assert_eq!(kind(), rejected, "an unrelated push does not continue the repair");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'repaired-head' WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
        let intent = db.active_merge_intent(&chore_id, PR).unwrap().unwrap();
        db.record_merge_intent_rearm(&intent.id, "repaired-head").unwrap();
        assert_eq!(kind(), None, "automatic resubmission clears the resolving state");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET merge_queue_state = NULL WHERE id = ?1", [&chore_id])
            .unwrap();
        db.note_merge_intent_left_queue_at_head(
            &chore_id,
            PR,
            "merge_conflict",
            crate::now_string().parse::<i64>().unwrap() + 10,
            Some("repaired-head"),
        )
        .unwrap();
        assert_eq!(
            kind(),
            rejected,
            "an older repair cannot own a later eviction of the same head"
        );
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
    fn repaired_conflict_names_gates_that_need_human_action() {
        for (ci, review, revision, blocked, actor, gate) in [
            (
                "fail",
                "reviewed_all_clear",
                false,
                false,
                MERGE_NEXT_ACTOR_HUMAN,
                "checks failed",
            ),
            (
                "success",
                "reviewed_with_findings",
                false,
                false,
                MERGE_NEXT_ACTOR_HUMAN,
                "findings",
            ),
            (
                "success",
                "not_reviewed",
                false,
                false,
                MERGE_NEXT_ACTOR_HUMAN,
                "review needed",
            ),
            (
                "fail",
                "reviewed_with_findings",
                true,
                false,
                MERGE_NEXT_ACTOR_BOSS,
                "repair review",
            ),
            (
                "fail",
                "reviewed_all_clear",
                true,
                true,
                MERGE_NEXT_ACTOR_HUMAN,
                "checks failed",
            ),
            (
                "in_progress",
                "reviewed_all_clear",
                false,
                false,
                MERGE_NEXT_ACTOR_BOSS,
                "required checks",
            ),
            (
                "success",
                "review_queued",
                false,
                false,
                MERGE_NEXT_ACTOR_BOSS,
                "repair review",
            ),
            (
                "fail",
                "review_queued",
                false,
                false,
                MERGE_NEXT_ACTOR_HUMAN,
                "checks failed",
            ),
        ] {
            let mut task = base_task();
            task.ci_required_state = Some(ci.into());
            task.ai_review_state = Some(review.into());
            task.has_in_progress_revision = revision;
            task.in_revision_blocked_only = blocked;
            task.merge_intent = Some(
                MergeIntent::builder()
                    .id("active")
                    .work_item_id("t1")
                    .pr_url(PR)
                    .status("active")
                    .approved_head_sha("original")
                    .requested_at("1")
                    .build(),
            );
            let signals = MergeBlockingSignals {
                has_github_conflict_eviction: true,
                has_finished_conflict_resolution: true,
                pr_head_sha: Some("repaired".into()),
                ..Default::default()
            };
            let state = resolve(&task, Some(&signals)).unwrap();
            assert_eq!(
                state.next_actor.as_deref(),
                Some(actor),
                "{ci}/{review}/{revision}/{blocked}"
            );
            assert!(state.status_line.contains(gate), "{}", state.status_line);
        }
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
    fn repaired_conflict_waits_for_checks_then_rearm_updates_a_warm_board_immediately() {
        use crate::board_caches::BoardCaches;
        use boss_metrics::population_timing::PopulationTrace;
        let db = test_db();
        let (product_id, id) = seed_review_chore(&db, "repair-readiness");
        let intent = db.record_merge_intent(&id, PR, Some("original")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE id = ?1",
                [&intent.id],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(
            &id,
            PR,
            "merge_conflict",
            crate::now_string().parse::<i64>().unwrap() - 10,
            Some("original"),
        )
        .unwrap();
        let mut model = None;
        let caches = BoardCaches::default();
        let mut card = || {
            db.refresh_board_projection(&product_id, &mut model, &mut PopulationTrace::disabled(), &caches, 100)
                .unwrap()
                .0
                .chores
                .into_iter()
                .find(|c| c.id == id)
                .unwrap()
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_mergeable_state = 'conflicting' WHERE id = ?1",
                [&id],
            )
            .unwrap();
        assert_eq!(
            card().merge_blocking_state.unwrap().kind,
            MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT
        );
        db.connect().unwrap().execute(
            "UPDATE tasks SET pr_mergeable_state = 'mergeable', pr_head_sha = 'repaired', ci_required_state = 'in_progress' WHERE id = ?1", [&id],
        ).unwrap();
        let unrecorded = card().merge_blocking_state.unwrap();
        assert_eq!(unrecorded.kind, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT);
        assert_eq!(unrecorded.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_HUMAN));
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO conflict_resolutions
             (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch,
              status, head_sha_before, head_sha_after, created_at, finished_at)
             VALUES ('published_repair', ?1, ?2, ?3, 2143, 'feat', 'main',
                     'succeeded', 'original', 'repaired', strftime('%s','now'), strftime('%s','now'))",
                rusqlite::params![id, product_id, PR],
            )
            .unwrap();
        let loaded = load_signals(&db.connect().unwrap(), &[(&id, PR)]).unwrap();
        assert!(loaded[&id].has_finished_conflict_resolution);
        let waiting = card();
        let badge = waiting.merge_blocking_state.unwrap();
        assert_eq!(badge.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_BOSS));
        assert!(badge.status_line.contains("waiting for required checks"));
        assert!(!waiting.ready_for_review);
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1", [&id])
            .unwrap();
        mark_head_reviewed_clean_at(&db, &id, "repaired");
        assert!(
            card()
                .merge_blocking_state
                .unwrap()
                .status_line
                .contains("checking the repaired")
        );
        db.record_merge_intent_rearm(&intent.id, "repaired").unwrap();
        let merged = card();
        assert_eq!(merged.merge_queue_state.as_deref(), Some("queued"));
        assert!(merged.merge_blocking_state.is_none());
        assert_eq!(merged.review_section, None, "queued cards leave the Review sections");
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

    #[test]
    fn ended_merge_intent_with_running_findings_revision_projects_merge_paused() {
        let mut t = base_task();
        t.merge_intent = Some(ended_intent(
            MERGE_INTENT_INVALIDATED,
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
            Some(
                "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
            ),
        ));
        t.has_in_progress_revision = true;
        t.ai_review_state = Some("reviewed_with_findings".to_owned());
        t.ai_review_badge = Some(Box::new(
            boss_protocol::AiReviewBadge::builder()
                .label("AI review: 4 findings")
                .system_image("exclamationmark.circle.fill")
                .tooltip("")
                .finding_count(4)
                .findings_revision_title("Fix review findings")
                .findings_revision_status("running")
                .build(),
        ));

        let state = resolve(&t, None).expect("merge_paused state");
        assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
        assert!(!state.blocks_review_progress());
        assert_eq!(state.badge_label, "Merge paused");
        assert_eq!(state.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_BOSS));
        assert_eq!(
            state.popover_title.as_deref(),
            Some("Merge paused: fixing review findings")
        );
        assert_eq!(
            state.next_step.as_deref(),
            Some(
                "Nothing for you to do yet: Fix review findings is fixing 4 findings (running); it will be re-reviewed, then request the merge again."
            )
        );
        assert!(!state.status_line.contains("Review the result, then merge again."));
    }

    #[test]
    fn ended_merge_intent_with_rereview_pending_projects_merge_paused() {
        let mut t = base_task();
        t.merge_intent = Some(ended_intent(
            MERGE_INTENT_INVALIDATED,
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
            Some(
                "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
            ),
        ));
        t.ai_reviewing = true;
        t.ai_review_state = Some("reviewing".to_owned());

        let state = resolve(&t, None).expect("merge_paused state");
        assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
        assert_eq!(state.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_BOSS));
        assert_eq!(state.popover_title.as_deref(), Some("Merge paused: re-review pending"));
        assert_eq!(
            state.next_step.as_deref(),
            Some(
                "Nothing for you to do yet: AI review is running; wait for it to finish, then request the merge again."
            )
        );
    }

    #[test]
    fn ended_merge_intent_human_reasons_state_your_action() {
        let mut t = base_task();
        t.merge_intent = Some(ended_intent(
            MERGE_INTENT_INVALIDATED,
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
            Some(
                "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
            ),
        ));
        // Revision is blocked on human -> human acts next.
        t.has_in_progress_revision = true;
        t.in_revision_blocked_only = true;
        let state = resolve(&t, None).expect("merge_blocked state");
        assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(state.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_HUMAN));
        assert_eq!(
            state.next_step.as_deref(),
            Some("Your action: review the result, then merge again.")
        );

        // Parked -> human acts next.
        t.has_in_progress_revision = false;
        t.in_revision_blocked_only = false;
        t.merge_intent = Some(ended_intent(
            MERGE_INTENT_INVALIDATED,
            Some(MERGE_INTENT_REASON_PARKED),
            None,
        ));
        let parked = resolve(&t, None).unwrap();
        assert_eq!(parked.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(parked.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_HUMAN));
        assert!(parked.next_step.as_deref().unwrap().starts_with("Your action: "));

        // Needs review -> human acts next.
        t.merge_intent = Some(ended_intent(
            MERGE_INTENT_NEEDS_REVIEW,
            None,
            Some("Review before merging: check diff"),
        ));
        let needs_review = resolve(&t, None).unwrap();
        assert_eq!(needs_review.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(needs_review.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_HUMAN));
        assert_eq!(
            needs_review.popover_title.as_deref(),
            Some("Merge blocked: review needed")
        );
        assert!(needs_review.next_step.as_deref().unwrap().starts_with("Your action: "));
    }

    #[test]
    fn ci_budget_exhausted_block_stays_when_later_head_checks_fail_and_clears_when_they_pass() {
        use crate::PrPollStateInput;
        use crate::board_caches::BoardCaches;
        use crate::board_projection::CachedProjection;
        use boss_metrics::population_timing::PopulationTrace;
        use boss_protocol::{MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED, WorkItem};

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "ci-budget-head-transitions");
        let mut model: Option<CachedProjection> = None;
        let mut read_card = |db: &WorkDb| -> Task {
            let (warm_tree, _) = db
                .refresh_board_projection(
                    &product_id,
                    &mut model,
                    &mut PopulationTrace::disabled(),
                    &BoardCaches::default(),
                    100,
                )
                .unwrap();
            let full_tree = db.get_work_tree_at(&product_id, 100).unwrap();
            assert_eq!(
                serde_json::to_value(&warm_tree).unwrap(),
                serde_json::to_value(&full_tree).unwrap(),
                "warm board projection must agree with full tree rebuild"
            );
            let warm_card = warm_tree.chores.into_iter().find(|c| c.id == chore_id).unwrap();
            let patch = db
                .get_work_runtime_patch(&product_id, std::slice::from_ref(&chore_id))
                .unwrap();
            let WorkItem::Chore(patch_card) = &patch.items[0].item else {
                panic!("expected chore in runtime patch");
            };
            assert_eq!(patch_card.merge_blocking_state, warm_card.merge_blocking_state);
            assert_eq!(patch_card.merge_intent, warm_card.merge_intent);
            let WorkItem::Chore(single_card) = db.get_work_item(&chore_id).unwrap() else {
                panic!("expected chore from get_work_item");
            };
            assert_eq!(single_card.merge_blocking_state, warm_card.merge_blocking_state);
            assert_eq!(single_card.merge_intent, warm_card.merge_intent);
            warm_card
        };

        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-1"),
                ..Default::default()
            },
        )
        .unwrap();
        db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
        for _ in 0..3 {
            db.increment_ci_attempts_used(&chore_id).unwrap();
        }

        // Head-1 fails checks and exhausts the CI-fix budget.
        db.mark_chore_blocked_ci_failure_exhausted(&chore_id, PR).unwrap();
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "fail",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-1"),
                ..Default::default()
            },
        )
        .unwrap();
        let on_head1 = read_card(&db);
        let block1 = on_head1
            .merge_blocking_state
            .as_ref()
            .expect("exhausted CI failure on head-1 must surface merge_blocked");
        assert_eq!(block1.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(block1.status_line, MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED);

        // Human-filed revision pushes head-2; checks start running (in_progress)
        // and the supersede path returns the parent to in_review with ci_attempts_used still 3.
        db.clear_chore_blocked_ci_failure(&chore_id, PR).unwrap();
        assert_eq!(db.get_ci_attempts_used(&chore_id).unwrap(), 3);
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "in_progress",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-2"),
                ..Default::default()
            },
        )
        .unwrap();
        let head2_running = read_card(&db);
        assert_eq!(
            head2_running.merge_blocking_state, None,
            "previous head's failing-CI block must not project onto head-2 while head-2 checks run"
        );
        assert_eq!(head2_running.merge_intent, None);

        // Head-2's required checks fail -> budget is still spent, so the block stays on head-2.
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "fail",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-2"),
                ..Default::default()
            },
        )
        .unwrap();
        let head2_failed = read_card(&db);
        let block2 = head2_failed
            .merge_blocking_state
            .as_ref()
            .expect("budget-exhausted block must stay when later head-2 checks also fail");
        assert_eq!(block2.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert_eq!(block2.status_line, MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED);
        assert_eq!(
            head2_failed
                .merge_intent
                .as_ref()
                .and_then(|i| i.decided_head_sha.as_deref()),
            Some("head-2")
        );

        // Later head-3's required checks pass (with ci_attempts_used still 3) -> block clears.
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-3"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(db.get_ci_attempts_used(&chore_id).unwrap(), 3);
        let head3_green = read_card(&db);
        assert_eq!(
            head3_green.merge_blocking_state, None,
            "budget-exhausted block must clear when head-3 required checks pass"
        );
        assert_eq!(head3_green.merge_intent, None);

        // Once head-3 cleared the episode, a later unrequested head-4 failure does not revive it.
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "fail",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-4"),
                ..Default::default()
            },
        )
        .unwrap();
        let head4_failed = read_card(&db);
        assert_eq!(head4_failed.merge_blocking_state, None);
        assert_eq!(head4_failed.merge_intent, None);
    }

    #[test]
    fn legacy_untagged_ci_budget_exhausted_row_clears_immediately_when_ci_is_green() {
        use crate::{MergeIntentEnd, PrPollStateInput};
        use boss_protocol::{MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED, MERGE_INTENT_REASON_NO_DECISION};

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "legacy-ci-budget");
        let intent = db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
        // Simulate a pre-fix database row recorded with generic `no_decision`
        // and `decided_head_sha = None` while the PR has since moved to a green head.
        db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_NO_DECISION,
                detail: Some(MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED.to_owned()),
                decided_head_sha: None,
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = '34e5038', ci_required_state = 'success', ci_attempts_used = 3 WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();

        // Even before the next poll writes to SQLite, reads recompute from current state.
        let before_poll = get_chore(&db, &product_id, &chore_id);
        assert_eq!(before_poll.merge_blocking_state, None);
        assert_eq!(before_poll.merge_intent, None);

        // And the next poll of that green head durably clears `on_card` and reports `changed`.
        let outcome = db
            .update_task_pr_poll_state(
                &chore_id,
                PrPollStateInput {
                    caller: "test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some("34e5038"),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(outcome.changed, "clearing stale on_card intent must flag changed");
        let on_card_count: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM merge_intents WHERE work_item_id = ?1 AND on_card = 1",
                [&chore_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(on_card_count, 0);
    }

    #[test]
    fn queue_ci_budget_exhausted_decline_clears_on_green_new_head_and_stays_when_new_head_fails() {
        use crate::{MergeIntentCiFixDecline, PrPollStateInput};

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "queue-ci-budget");
        db.set_ci_attempt_budget(&chore_id, Some(0)).unwrap();
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-1"),
                ..Default::default()
            },
        )
        .unwrap();
        db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 5 WHERE work_item_id = ?1",
                [&chore_id],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "failed_checks", i64::MAX / 2, Some("head-1"))
            .unwrap();
        assert!(
            db.decline_owed_merge_intent_ci_fix(&chore_id, PR, MergeIntentCiFixDecline::BudgetExhausted)
                .unwrap()
        );

        // On head-1 (where the merge queue failed checks), the block surfaces even though branch CI is green.
        let on_head1 = get_chore(&db, &product_id, &chore_id);
        assert_eq!(
            on_head1.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
        );

        // Moving to head-2 whose checks fail keeps a budget-exhausted block on head-2.
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "fail",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-2"),
                ..Default::default()
            },
        )
        .unwrap();
        let on_head2_fail = get_chore(&db, &product_id, &chore_id);
        assert_eq!(
            on_head2_fail.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
        );

        // Moving to head-3 whose checks pass clears the block.
        db.update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-3"),
                ..Default::default()
            },
        )
        .unwrap();
        let on_head3_green = get_chore(&db, &product_id, &chore_id);
        assert_eq!(on_head3_green.merge_blocking_state, None);
        assert_eq!(on_head3_green.merge_intent, None);
    }

    fn poll(db: &WorkDb, chore_id: &str, ci: &str, head: &str) {
        db.update_task_pr_poll_state(
            chore_id,
            crate::PrPollStateInput {
                caller: "test",
                ci_required_state: ci,
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some(head),
                ..Default::default()
            },
        )
        .unwrap();
    }

    fn on_card_count(db: &WorkDb, chore_id: &str) -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM merge_intents WHERE work_item_id = ?1 AND on_card = 1",
                [chore_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn seed_branch_ci_budget_exhausted(db: &WorkDb, chore_id: &str, head: &str) {
        poll(db, chore_id, "fail", head);
        db.record_merge_intent(chore_id, PR, Some(head)).unwrap();
        for _ in 0..3 {
            db.increment_ci_attempts_used(chore_id).unwrap();
        }
        db.mark_chore_blocked_ci_failure_exhausted(chore_id, PR).unwrap();
        assert_eq!(on_card_count(db, chore_id), 1);
    }

    fn assert_budget_block_cleared(db: &WorkDb, product_id: &str, chore_id: &str) {
        assert_eq!(on_card_count(db, chore_id), 0);
        let card = get_chore(db, product_id, chore_id);
        assert_eq!(card.merge_blocking_state, None);
        assert_eq!(card.merge_intent, None);
    }

    #[test]
    fn branch_ci_budget_exhausted_clears_on_green_even_when_parent_stays_blocked() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "branch-green-still-blocked");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
                [&product_id],
            )
            .unwrap();
        seed_branch_ci_budget_exhausted(&db, &chore_id, "head-a");

        poll(&db, &chore_id, "fail", "head-b");
        let after_b_fail = get_chore(&db, &product_id, &chore_id);
        assert_eq!(
            after_b_fail
                .merge_intent
                .as_ref()
                .and_then(|i| i.decided_head_sha.as_deref()),
            Some("head-b")
        );
        assert_eq!(after_b_fail.status, TaskStatus::Blocked);
        assert_eq!(after_b_fail.blocked_reason.as_deref(), Some("ci_failure_exhausted"));

        poll(&db, &chore_id, "success", "head-b");
        let after_green = get_chore(&db, &product_id, &chore_id);
        assert_eq!(
            after_green.status,
            TaskStatus::Blocked,
            "maintenance-off leaves the parent blocked; only the merge-block sentence must clear"
        );
        assert_eq!(after_green.blocked_reason.as_deref(), Some("ci_failure_exhausted"));
        assert_budget_block_cleared(&db, &product_id, &chore_id);
    }

    #[test]
    fn queue_ci_budget_exhausted_is_retained_on_same_head_when_branch_ci_is_green() {
        use crate::MergeIntentCiFixDecline;

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "queue-same-head-retain");
        db.set_ci_attempt_budget(&chore_id, Some(0)).unwrap();
        poll(&db, &chore_id, "success", "head-1");
        db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 5 WHERE work_item_id = ?1",
                [&chore_id],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&chore_id, PR, "failed_checks", i64::MAX / 2, Some("head-1"))
            .unwrap();
        assert!(
            db.decline_owed_merge_intent_ci_fix(&chore_id, PR, MergeIntentCiFixDecline::BudgetExhausted)
                .unwrap()
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure_exhausted' WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();

        poll(&db, &chore_id, "success", "head-1");
        assert_eq!(on_card_count(&db, &chore_id), 1);
        let card = get_chore(&db, &product_id, &chore_id);
        let block = card
            .merge_blocking_state
            .as_ref()
            .expect("genuine same-head queue-budget decline must stay on the card");
        assert_eq!(block.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        assert!(
            card.merge_intent
                .as_ref()
                .is_some_and(|i| i.is_queue_ci_budget_exhausted())
        );
    }

    #[test]
    fn budget_exhausted_on_card_clears_on_raise_reset_retry_validated_green_and_signal_retirement() {
        let db = test_db();

        let (product_raise, chore_raise) = seed_review_chore(&db, "clear-raise");
        seed_branch_ci_budget_exhausted(&db, &chore_raise, "head-1");
        db.set_ci_attempt_budget(&chore_raise, Some(6)).unwrap();
        assert_budget_block_cleared(&db, &product_raise, &chore_raise);

        let (product_reset, chore_reset) = seed_review_chore(&db, "clear-reset");
        seed_branch_ci_budget_exhausted(&db, &chore_reset, "head-1");
        db.reset_ci_attempts_used(&chore_reset).unwrap();
        assert_budget_block_cleared(&db, &product_reset, &chore_reset);

        let (product_retry, chore_retry) = seed_review_chore(&db, "clear-retry");
        seed_branch_ci_budget_exhausted(&db, &chore_retry, "head-1");
        db.retry_ci_remediation_for_work_item(&chore_retry).unwrap();
        assert_budget_block_cleared(&db, &product_retry, &chore_retry);

        let (product_green, chore_green) = seed_review_chore(&db, "clear-validated-green");
        seed_branch_ci_budget_exhausted(&db, &chore_green, "head-1");
        let attempt = db
            .insert_ci_remediation(
                crate::CiRemediationInsertInput::builder()
                    .product_id(&product_green)
                    .work_item_id(&chore_green)
                    .pr_url(PR)
                    .pr_number(2143)
                    .head_branch("feat")
                    .head_sha_at_trigger("head-1")
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("pr_branch_ci")
                    .build(),
            )
            .unwrap()
            .unwrap();
        db.mark_ci_remediation_validated_green(&attempt.id, Some("head-1"))
            .unwrap();
        assert_budget_block_cleared(&db, &product_green, &chore_green);

        let (product_retire, chore_retire) = seed_review_chore(&db, "clear-retire");
        seed_branch_ci_budget_exhausted(&db, &chore_retire, "head-1");
        db.clear_resolved_pr_signal(&chore_retire, PR, true).unwrap();
        assert_budget_block_cleared(&db, &product_retire, &chore_retire);
    }

    #[test]
    fn budget_exhausted_clear_paths_leave_non_budget_needs_review_intents_alone() {
        use crate::MergeIntentEnd;
        use boss_protocol::MERGE_INTENT_REASON_NO_DECISION;

        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "leave-semantic");
        poll(&db, &chore_id, "fail", "head-1");
        let intent = db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
        db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_NO_DECISION,
                detail: Some("Review before merging: src/lib.rs changes public behavior.".into()),
                decided_head_sha: Some("head-1".into()),
            },
        )
        .unwrap();
        assert_eq!(on_card_count(&db, &chore_id), 1);

        db.set_ci_attempt_budget(&chore_id, Some(8)).unwrap();
        db.reset_ci_attempts_used(&chore_id).unwrap();
        db.retry_ci_remediation_for_work_item(&chore_id).unwrap();
        db.clear_resolved_pr_signal(&chore_id, PR, true).unwrap();

        assert_eq!(on_card_count(&db, &chore_id), 1);
        let card = get_chore(&db, &product_id, &chore_id);
        assert_eq!(
            card.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
        );
        assert!(card.merge_intent.is_some());
    }

    #[test]
    fn fail_poll_clears_budget_exhausted_after_product_budget_raise_and_honors_used_guard() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "product-budget-raise");
        seed_branch_ci_budget_exhausted(&db, &chore_id, "head-1");
        db.connect()
            .unwrap()
            .execute("UPDATE products SET ci_attempt_budget = 6 WHERE id = ?1", [&product_id])
            .unwrap();
        poll(&db, &chore_id, "fail", "head-1");
        assert_budget_block_cleared(&db, &product_id, &chore_id);

        let (product_zero, chore_zero) = seed_review_chore(&db, "used-zero-guard");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET ci_attempt_budget = 0 WHERE id = ?1",
                [&product_zero],
            )
            .unwrap();
        poll(&db, &chore_zero, "fail", "head-1");
        db.record_merge_intent(&chore_zero, PR, Some("head-1")).unwrap();
        db.mark_chore_blocked_ci_failure_exhausted(&chore_zero, PR).unwrap();
        assert_eq!(on_card_count(&db, &chore_zero), 1);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET ci_attempt_budget = 6 WHERE id = ?1",
                [&product_zero],
            )
            .unwrap();
        poll(&db, &chore_zero, "fail", "head-1");
        assert_eq!(
            on_card_count(&db, &chore_zero),
            1,
            "fail-poll budget refresh requires ci_attempts_used > 0"
        );
    }
}
