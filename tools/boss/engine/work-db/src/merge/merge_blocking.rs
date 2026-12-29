//! Engine-derived merge-blocking state for PR cards.
//!
//! Reconciles GitHub mergeability (`pr_mergeable_state`), Trunk merge-queue
//! intents (`trunk_merge_intents`), standing merge requests (`merge_intents`),
//! and active conflict resolutions (`conflict_resolutions` / in-progress
//! revisions) into a single plain-language `MergeBlockingState` on `Task`.
//! Clients render it directly without re-deriving from raw engine states.
//!
//! # Invariant: a standing merge request is the engine's to finish
//!
//! While a merge is requested, a cause the engine can fix (a merge conflict, or
//! a merge queue rejecting failing checks) is never handed back to the person.
//! They are asked to act only once a durable record says the engine stopped:
//! the request ended, or the repair was declined or failed
//! (`tools/boss/docs/merge-intent.md:58`). [`engine_owned_next_step`] is the
//! one place that decides this; every status surface reads its result, so no
//! surface gets a second rule. A new blocking state or dequeue reason must be
//! covered by `a_standing_request_never_hands_an_engine_fixable_cause_to_the_person`
//! in `merge_blocking_tests.rs`.

use std::collections::{HashMap, HashSet};

use boss_protocol::{
    MERGE_BLOCKING_KIND_CONFLICT, MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_MERGE_PAUSED,
    MERGE_BLOCKING_KIND_QUEUE_REJECTED, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI,
    MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT, MERGE_BLOCKING_KIND_REPAIRING_CHECKS,
    MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_ACTIVE, MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED,
    MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_BLOCKED, MERGE_INTENT_REASON_CHANGES_REQUESTED,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_INTENT_REASON_PARKED,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MergeBlockingState, MergeIntent, NEXT_ACTOR_BOSS, NEXT_ACTOR_HUMAN,
    Task, TaskKind, TaskStatus,
};
use rusqlite::{Connection, params_from_iter};

use crate::merge_conflict_merging::RESOLVING_MERGE_CONFLICT;
use crate::merge_intent::TRUNK_INTENT_STATUS_REPAIR_DECLINED;
use crate::schema_init::{table_exists, table_has_column};
use crate::trunk_merge_intents::{TRUNK_INTENT_SUBMIT_FAILED, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT};
use crate::{Result, collect_rows};

pub(crate) const MIGRATION_ID: &str = "20261202_1800_merge_blocking_board_journal";
pub(crate) const QUEUE_DEPARTURES_MIGRATION_ID: &str = "20261202_2200_github_queue_departures";
pub(crate) const CI_REMEDIATIONS_BOARD_JOURNAL_MIGRATION_ID: &str = "20261204_1845_ci_remediations_board_journal";

/// GitHub merge-queue dequeue cause stored independently of a Boss merge request.
const GITHUB_DEQUEUE_FAILED_CHECKS: &str = "failed_checks";
const GITHUB_DEQUEUE_MERGE_CONFLICT: &str = "merge_conflict";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if table_exists(conn, "merge_intents")? && !table_has_column(conn, "merge_intents", "last_dequeue_reason")? {
        conn.execute_batch("ALTER TABLE merge_intents ADD COLUMN last_dequeue_reason TEXT")?;
    }
    install_journal_triggers(conn)
}

/// Observed GitHub dequeue cause stored on the task row so it survives
/// without a Boss merge request. A later enqueue, submission, or merge
/// clears the columns. Columns on `tasks` reuse that table's board journal.
pub(crate) fn migrate_github_queue_departures(conn: &Connection) -> Result<()> {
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

/// Journal `ci_remediations` into `board_changes` so incremental board
/// projections stay fresh when CI repair state changes.
pub(crate) fn migrate_ci_remediations_board_journal(conn: &Connection) -> Result<()> {
    install_journal_triggers(conn)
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

/// A clean observation of a replacement head ends the old conflict dequeue.
/// Keep same-head queue conflicts: they can involve another queued PR even
/// when this PR merges cleanly with main. Unknown heads need a recorded repair.
pub(crate) fn reconcile_conflict_dequeue(conn: &Connection, id: &str) -> Result<bool> {
    if !crate::merge_intent::end_reconciliation_enabled(conn)? {
        return Ok(false);
    }
    let task_changed = conn.execute(
        "UPDATE tasks SET github_dequeue_reason = NULL, github_dequeue_pr_url = NULL,
             github_dequeue_at = NULL, github_dequeue_head_sha = NULL
         WHERE id = ?1 AND github_dequeue_reason = 'merge_conflict'
           AND github_dequeue_pr_url = pr_url AND NULLIF(TRIM(pr_head_sha), '') IS NOT NULL
           AND (NULLIF(TRIM(github_dequeue_head_sha), '') IS NOT NULL
                AND github_dequeue_head_sha != pr_head_sha
                OR EXISTS (SELECT 1 FROM conflict_resolutions repair
                    WHERE repair.work_item_id = tasks.id AND repair.pr_url = tasks.pr_url
                      AND repair.status = 'succeeded' AND repair.head_sha_after = tasks.pr_head_sha
                      AND CAST(repair.finished_at AS INTEGER) >= tasks.github_dequeue_at))",
        [id],
    )? > 0;
    let intent_changed = if task_changed {
        conn.execute(
            "UPDATE merge_intents SET last_dequeue_reason = NULL
             WHERE work_item_id = ?1 AND status = 'active' AND last_dequeue_reason = 'merge_conflict'
               AND pr_url = (SELECT pr_url FROM tasks WHERE id = ?1)",
            [id],
        )? > 0
    } else {
        conn.execute(
            "UPDATE merge_intents SET last_dequeue_reason = NULL
             WHERE work_item_id = ?1 AND status = 'active' AND last_dequeue_reason = 'merge_conflict'
               AND EXISTS (
                   SELECT 1 FROM tasks t
                   WHERE t.id = merge_intents.work_item_id
                     AND t.pr_url = merge_intents.pr_url
                     AND t.github_dequeue_reason IS NULL
                     AND NULLIF(TRIM(t.pr_head_sha), '') IS NOT NULL
                     AND (
                         (NULLIF(TRIM(merge_intents.approved_head_sha), '') IS NOT NULL
                          AND merge_intents.approved_head_sha != t.pr_head_sha)
                         OR EXISTS (
                             SELECT 1 FROM conflict_resolutions repair
                             WHERE repair.work_item_id = t.id AND repair.pr_url = t.pr_url
                               AND repair.status = 'succeeded' AND repair.head_sha_after = t.pr_head_sha
                               AND (merge_intents.last_dequeue_at IS NULL
                                    OR CAST(repair.finished_at AS INTEGER) >= merge_intents.last_dequeue_at)
                         )
                     )
               )",
            [id],
        )? > 0
    };
    Ok(task_changed || intent_changed)
}

/// Item-scoped board_changes for Trunk intents, conflict-resolution rows, and
/// CI remediation rows that board derivations read. Named `board_changes_*` so
/// `board_projection_schema::refine_triggers` recreates them.
pub(crate) fn install_journal_triggers(conn: &Connection) -> Result<()> {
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
    if table_exists(conn, "merge_conflict_owed_fixes")? {
        for operation in ["INSERT", "UPDATE"] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS board_changes_merge_conflict_owed_fixes_{operation}
                 AFTER {operation} ON merge_conflict_owed_fixes BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT work_item_id, 'merge_conflict_owed_fixes' FROM merge_intents
                  WHERE id = NEW.merge_intent_id;
                 END;"
            ))?;
        }
    }
    if table_exists(conn, "ci_remediations")? {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS board_changes_ci_remediations_INSERT
             AFTER INSERT ON ci_remediations BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'ci_remediations' WHERE NEW.work_item_id IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_ci_remediations_UPDATE
             AFTER UPDATE OF work_item_id, pr_url, head_sha_at_trigger, status, failure_reason ON ci_remediations BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'ci_remediations' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;
             CREATE TRIGGER IF NOT EXISTS board_changes_ci_remediations_DELETE
             AFTER DELETE ON ci_remediations BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'ci_remediations' WHERE OLD.work_item_id IS NOT NULL;
             END;",
        )?;
    }
    Ok(())
}

pub(crate) fn sql_placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// Run one best-effort `attach` query, logging prepare, bind/execute, and
/// row-mapping failures instead of silently dropping the data they would
/// have contributed to the card. `None` means the query failed; callers
/// leave the corresponding signals untouched, matching the old
/// `if let Ok(..)` chain's fall-through.
fn attach_rows<T>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    caller: &str,
    what: &str,
) -> Option<Vec<T>> {
    let mut stmt = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to prepare {what}");
            return None;
        }
    };
    let rows = match stmt.query_map(params, map) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to execute {what}");
            return None;
        }
    };
    match collect_rows(rows) {
        Ok(rows) => Some(rows),
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to read {what} rows");
            None
        }
    }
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
    pub id: String,
    pub title: String,
    pub status: String,
}

/// The conflict-fix revision of a stopped merge-conflict attempt, parked on
/// [`crate::BLOCKED_REASON_SPAWNING_ATTEMPT_RETIRED`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoppedConflictFix {
    pub revision_name: String,
    /// How the attempt ended (`failed: <reason>`), as the revision states it.
    pub outcome: String,
}

/// Per-task signals loaded from side tables in batch.
#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct MergeBlockingSignals {
    pub pr_head_sha: Option<String>,
    pub trunk_intent: Option<TrunkIntentSummary>,
    #[builder(default)]
    pub has_active_conflict_resolution: bool,
    pub active_conflict_revision_id: Option<String>,
    /// Name of an open conflict attempt's revision that is parked or failed
    /// to dispatch.
    pub halted_conflict_fix: Option<String>,
    #[builder(default)]
    pub has_finished_conflict_resolution: bool,
    pub stopped_conflict_reason: Option<String>,
    /// Set when the stopped attempt's own conflict-fix revision is parked by
    /// the retired-attempt gate. Requesting merge again re-dispatches it.
    pub stopped_conflict_fix: Option<StoppedConflictFix>,
    #[builder(default)]
    pub has_github_ci_eviction: bool,
    #[builder(default)]
    pub has_github_conflict_eviction: bool,
    /// A CI repair for the current head is pending or running.
    #[builder(default)]
    pub has_live_ci_repair: bool,
    /// The latest CI repair for the current head failed or was abandoned, with
    /// none running.
    #[builder(default)]
    pub ci_repair_stopped: bool,
    #[builder(default)]
    pub active_revisions: Vec<ActiveRevisionSummary>,
    pub ending_revision: Option<String>,
    #[builder(default)]
    pub review_admission_pending: bool,
    /// The `merge_conflict_engine_owned` kill switch: a conflict under a
    /// standing merge request is the engine's to resolve.
    #[builder(default)]
    pub engine_owns_conflicts: bool,
    /// The `review_waiting_on_person_in_ready` kill switch is off.
    #[builder(default)]
    pub review_waiting_switched_off: bool,
    /// `task.operator_question` was projected from scope decisions that all
    /// have `holds_merge_intent = 0`, so it does not hold the merge request.
    #[builder(default)]
    pub non_holding_projected_question: bool,
    /// The unsettled conflict a queue or a refused merge reported for the
    /// standing request.
    pub owed_conflict_fix: Option<crate::merge_conflict_handoff::OwedConflictFix>,
}

/// Shared predicate for whether a card currently has a requested merge (either
/// an active Boss standing merge request or a live GitHub queue / auto-merge
/// submission). Shared by `merge_blocking::attach`, `merge_popover::attach`,
/// and `merge_popover::resolve_with_admission`.
pub(crate) fn has_requested_merge(task: &Task) -> bool {
    task.merge_intent.as_ref().is_some_and(|intent| intent.is_active())
        || matches!(task.merge_queue_state.as_deref(), Some("queued" | "auto_merge_enabled"))
}

/// Shared precedence between a current PR conflict and an ended merge request,
/// used by both `merge_blocking::resolve` and `merge_popover::resolve_with_admission`
/// so the card subtitle and merge popover never disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConflictResolutionState {
    /// PR is conflicting and conflict resolution is deferred until a merge is requested.
    Deferred,
    /// PR is conflicting and needs attention (not deferred).
    NeedsAttention,
}

/// Returns whether a current PR conflict outranks an ended merge request.
///
/// Only a pending owner decision (`needs_review` without an in-flight revision
/// or re-review) outranks a live pull-request conflict. A lapsed or invalidated
/// request does not hide a current conflict (whether deferred or immediate),
/// unless a revision is actively in flight for it.
pub(crate) fn current_conflict_over_ended_intent(
    task: &Task,
    has_active_trunk_intent: bool,
    ended_intent: Option<&MergeIntent>,
    revision_in_flight: bool,
    rereview_pending: bool,
) -> Option<ConflictResolutionState> {
    let is_pr_conflicting = task.pr_mergeable_state.as_deref() == Some("conflicting");
    let is_conflict_blocked = task.blocked_reason.as_deref() == Some("merge_conflict");
    let clean = task.pr_mergeable_state.as_deref() == Some("mergeable");
    if !(is_pr_conflicting || (!clean && is_conflict_blocked)) {
        return None;
    }
    if revision_in_flight && ended_intent.is_some() {
        return None;
    }
    if !rereview_pending && ended_intent.is_some_and(|intent| intent.status == MERGE_INTENT_NEEDS_REVIEW) {
        return None;
    }
    let merge_requested = task.merge_intent.as_ref().is_some_and(|i| i.is_active()) || has_active_trunk_intent;
    if is_pr_conflicting && task.conflict_resolution_deferred && !merge_requested && !is_conflict_blocked {
        Some(ConflictResolutionState::Deferred)
    } else {
        Some(ConflictResolutionState::NeedsAttention)
    }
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
    let candidate_ids: Vec<String> = candidates.iter().map(|(id, _)| (*id).to_owned()).collect();

    let mut signals = match load_signals(conn, &candidates) {
        Ok(signals) => signals,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to attach merge_blocking_state; ignoring");
            return;
        }
    };

    let requested: Vec<_> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| {
            !task.status.is_terminal()
                && task.pr_url.is_some()
                && has_requested_merge(task)
                && signals
                    .get(&task.id)
                    .is_some_and(|s| s.has_finished_conflict_resolution)
        })
        .map(|task| task.id.as_str())
        .collect();
    if !requested.is_empty() {
        match crate::WorkDb::pre_merge_review_admission_candidates_in(conn, Some(&requested)) {
            Ok(admissions) => {
                for candidate in admissions {
                    signals.entry(candidate.task_id).or_default().review_admission_pending = true;
                }
            }
            Err(error) => tracing::warn!(?error, "{caller}: failed to load pending merge review admissions"),
        }
    }

    let active_intent_ids: Vec<&str> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| {
            task.kind != TaskKind::Revision
                && !task.status.is_terminal()
                && task.pr_url.is_some()
                && task.merge_intent.as_ref().is_some_and(|intent| intent.is_active())
        })
        .map(|task| task.id.as_str())
        .collect();
    if !active_intent_ids.is_empty() {
        let placeholders = sql_placeholders(active_intent_ids.len());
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
        if let Some(gh_rows) = attach_rows(
            conn,
            &gh_eviction_sql,
            params_from_iter(active_intent_ids.iter().copied()),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
            caller,
            "merge-intent queue-departure evidence",
        ) {
            for (id, last_dequeue_reason, fix_owed_since) in gh_rows {
                apply_github_dequeue_reason(
                    signals.entry(id).or_default(),
                    last_dequeue_reason.as_deref(),
                    fix_owed_since,
                );
            }
        }
    }
    attach_conflict_ownership(conn, &candidate_ids, &mut signals, caller);
    if !crate::review_waiting::enabled_or_default(conn) {
        for id in &candidate_ids {
            signals.entry(id.clone()).or_default().review_waiting_switched_off = true;
        }
    }

    let ending_ids: Vec<&str> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| {
            task.kind != TaskKind::Revision
                && !task.status.is_terminal()
                && task.pr_url.is_some()
                && task.merge_intent.as_ref().is_some_and(|intent| {
                    intent.reason.as_deref() == Some(boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
                        && intent
                            .detail
                            .as_deref()
                            .is_some_and(|d| !d.contains("The revision that ended this request was"))
                })
        })
        .map(|task| task.id.as_str())
        .collect();
    if !ending_ids.is_empty() {
        let placeholders = sql_placeholders(ending_ids.len());
        let ending_sql = format!(
            "SELECT mi.work_item_id, t.name FROM merge_intents mi
             JOIN tasks t ON t.parent_task_id = mi.work_item_id
             WHERE mi.work_item_id IN ({placeholders}) AND mi.reason = 'non_remediation_revision'
               AND mi.on_card = 1 AND mi.detail NOT LIKE '%The revision that ended this request was%'
               AND t.kind = 'revision' AND t.created_via NOT LIKE 'ci-fix:%'
               AND t.created_via NOT LIKE 'merge-conflict:%'
               AND CAST(t.created_at AS INTEGER) >= MAX(CAST(mi.created_at AS INTEGER), CAST(mi.ended_at AS INTEGER) - 5)
               AND CAST(t.created_at AS INTEGER) <= CAST(mi.ended_at AS INTEGER)
             ORDER BY t.rowid ASC"
        );
        if let Some(rows) = attach_rows(
            conn,
            &ending_sql,
            params_from_iter(ending_ids.iter().copied()),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            caller,
            "ending-revision lookup",
        ) {
            for (id, name) in rows {
                signals.entry(id).or_default().ending_revision.get_or_insert(name);
            }
        }
    }

    let question_ids: Vec<&str> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| {
            task.kind != TaskKind::Revision
                && !task.status.is_terminal()
                && task.pr_url.is_some()
                && task.operator_question.is_some()
        })
        .map(|task| task.id.as_str())
        .collect();
    if !question_ids.is_empty() {
        match crate::review_waiting::non_holding_projected_question_ids(conn, &question_ids) {
            Ok(non_holding) => {
                for id in non_holding {
                    signals.entry(id).or_default().non_holding_projected_question = true;
                }
            }
            Err(error) => tracing::warn!(?error, "{caller}: failed to classify projected scope questions"),
        }
    }

    attach_active_revisions(tasks, chores, &mut signals);
    label_revisions_without_a_worker(conn, &mut signals);

    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        project(task, signals.get(&task.id));
    }
}

/// Everything `attach` does to one board row once its signals are loaded:
/// drops an ended merge request that no longer describes the pull request,
/// stamps the gate's verdict, and marks a request decided on an older head.
/// The merge popover reads the row afterwards, so its tests run rows through
/// this rather than repeating the steps.
pub(crate) fn project(task: &mut Task, sig: Option<&MergeBlockingSignals>) {
    if task.kind == TaskKind::Revision || task.status.is_terminal() || task.pr_url.is_none() {
        task.merge_blocking_state = None;
        return;
    }
    let current_head = sig.and_then(|s| s.pr_head_sha.as_deref());
    if let Some(intent) = task.merge_intent.as_ref()
        && !intent.is_active()
        && !ended_intent_applies_to_current_state(task, intent, current_head)
    {
        task.merge_intent = None;
    }
    task.merge_revision_work = sig.and_then(|s| revision_work(&s.active_revisions));
    if let Some(name) = sig.and_then(|s| s.ending_revision.as_deref())
        && let Some(intent) = task.merge_intent.as_mut()
        && let Some(detail) = intent.detail.as_mut()
        && !detail.contains("The revision that ended this request was")
    {
        detail.push_str(&format!(" The revision that ended this request was “{name}”."));
    }
    task.merge_blocking_state = resolve(task, sig).map(Box::new);
    crate::status_reason::refine_merge_conflict_blocked_summary(task);
    crate::ci::ci_repair_status::refine_merge_owner(task);
    if sig.is_some_and(|s| s.engine_owns_conflicts && !s.has_live_ci_repair) {
        refine_handed_back_ci_blocked_summary(task);
    }
    apply_stale_head_on_intent(task, sig);
}

/// Once the card has handed failing checks back to the person, a
/// `ci_failure` block must not keep reporting a repair in progress.
fn refine_handed_back_ci_blocked_summary(task: &mut Task) {
    let handed_back = task.merge_blocking_state.as_ref().is_some_and(|state| {
        state.kind == MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI && state.next_actor.as_deref() == Some(NEXT_ACTOR_HUMAN)
    });
    if !handed_back
        || task.status != TaskStatus::Blocked
        || task.blocked_reason.as_deref() != Some("ci_failure")
        || task.has_in_progress_ci_fix_revision
    {
        return;
    }
    if let Some(summary) = task.blocked_status_summary.as_mut() {
        summary.tone = "attention".to_owned();
        summary.summary = "Blocked: CI repair stopped".to_owned();
        summary.next_actor = Some(NEXT_ACTOR_HUMAN.to_owned());
    }
}

/// Whether conflicts under a standing request are the engine's to resolve, and
/// the fixes it still owes. Covers every candidate because a
/// Trunk request has no `merge_intents` row to look for.
fn attach_conflict_ownership(
    conn: &Connection,
    ids: &[String],
    signals: &mut HashMap<String, MergeBlockingSignals>,
    caller: &str,
) {
    use crate::merge_conflict_handoff::{engine_owns_conflicts, owed_fixes_on};
    match engine_owns_conflicts(conn) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::warn!(?error, "{caller}: could not read who owns merge conflicts");
            return;
        }
    }
    for id in ids {
        signals.entry(id.clone()).or_default().engine_owns_conflicts = true;
    }
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    match owed_fixes_on(conn, &ids) {
        Ok(owed) => {
            for (id, fix) in owed {
                signals.entry(id).or_default().owed_conflict_fix = Some(fix);
            }
        }
        Err(error) => tracing::warn!(?error, "{caller}: could not read unresolved merge conflicts"),
    }
}

fn attach_active_revisions(tasks: &[Task], chores: &[Task], signals: &mut HashMap<String, MergeBlockingSignals>) {
    let mut parent_lookup: HashMap<&str, (&TaskKind, Option<&str>)> = HashMap::new();
    for t in tasks.iter().chain(chores.iter()) {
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

    for rev in tasks.iter().chain(chores.iter()) {
        if rev.kind != TaskKind::Revision
            || rev.deleted_at.is_some()
            || rev.archived_at.is_some()
            || rev.archived_by.is_some()
            || !rev.status.can_still_change_pr()
            || rev.status == TaskStatus::Blocked
            || crate::merge_intent_board::is_halted(rev)
        {
            continue;
        }
        let Some(root_id) = walk_to_root(&rev.id) else {
            continue;
        };
        record_active_revision(
            signals.entry(root_id).or_default(),
            &rev.id,
            &rev.name,
            revision_run_label(&rev.status),
        );
    }
}

fn revision_run_label(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Todo => "queued",
        TaskStatus::Active => "running",
        _ => "pending",
    }
}

/// A revision stays `active` while Boss replaces a dead worker; nothing is
/// running it until the next one starts, so do not say it is.
fn label_revisions_without_a_worker(conn: &Connection, signals: &mut HashMap<String, MergeBlockingSignals>) {
    for revision in signals.values_mut().flat_map(|sig| &mut sig.active_revisions) {
        if revision.status == "running" && lost_its_worker(conn, &revision.id).unwrap_or(false) {
            revision.status = WAITING_FOR_WORKER.to_owned();
        }
    }
}

fn lost_its_worker(conn: &Connection, revision_id: &str) -> Result<bool> {
    if crate::merge_intent_board::has_running_worker(conn, revision_id)? {
        return Ok(false);
    }
    // The latest coding worker that actually launched. A replacement may
    // already have a `ready` execution row; it has not started, so the worker
    // it replaces is still the one this label describes.
    let mut stmt = conn.prepare(
        "SELECT e.kind, e.status,
                (SELECT r.status FROM work_runs r
                 WHERE r.execution_id = e.id ORDER BY r.created_at DESC, r.id DESC LIMIT 1)
         FROM work_executions e
         WHERE e.work_item_id = ?1
           AND EXISTS (SELECT 1 FROM work_runs r WHERE r.execution_id = e.id)
         ORDER BY e.created_at DESC, e.id DESC",
    )?;
    let mut rows = stmt.query([revision_id])?;
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let Ok(kind) = kind.parse::<boss_protocol::ExecutionKind>() else {
            continue;
        };
        if !crate::merge_intent_board::is_coding_execution(&kind) {
            continue;
        }
        let status: String = row.get(1)?;
        let run_status: Option<String> = row.get(2)?;
        return Ok(match status.as_str() {
            // A finished repair held for its review is not waiting on a
            // worker: the worker did its job.
            "completed" => false,
            "failed" | "orphaned" | "abandoned" => true,
            "running" | "waiting_human" => {
                run_status.is_some_and(|status| crate::navigator_projection::RUN_EXITED.contains(&status.as_str()))
            }
            _ => false,
        });
    }
    Ok(false)
}

const WAITING_FOR_WORKER: &str = "waiting for a worker";

fn record_active_revision(entry: &mut MergeBlockingSignals, id: &str, title: &str, status_label: &str) {
    if entry.active_revisions.iter().any(|r| r.id == id) {
        return;
    }
    entry.active_revisions.push(ActiveRevisionSummary {
        id: id.to_owned(),
        title: title.to_owned(),
        status: status_label.to_owned(),
    });
}

fn revision_work(revisions: &[ActiveRevisionSummary]) -> Option<String> {
    let mut sentences = Vec::new();
    for status in ["running", WAITING_FOR_WORKER, "queued", "pending"] {
        let titles: Vec<&str> = revisions
            .iter()
            .filter(|r| r.status == status)
            .map(|r| r.title.as_str())
            .collect();
        if !titles.is_empty() {
            let verb = if titles.len() == 1 { "is" } else { "are" };
            sentences.push(format!("{} {verb} {status}", titles.join(" and ")));
        }
    }
    (!sentences.is_empty()).then(|| sentences.join("; "))
}

fn load_signals(conn: &Connection, candidates: &[(&str, &str)]) -> Result<HashMap<String, MergeBlockingSignals>> {
    let ids: Vec<&str> = candidates.iter().map(|(id, _)| *id).collect();
    let pr_by_id: HashMap<&str, &str> = candidates.iter().copied().collect();
    let placeholders = sql_placeholders(ids.len());

    let mut result: HashMap<String, MergeBlockingSignals> = HashMap::new();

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
        "SELECT cr.work_item_id, cr.pr_url, cr.revision_task_id,
                CASE WHEN rt.status IN ('todo', 'active')
                          AND (NULLIF(rt.dispatch_failed_reason, '') IS NOT NULL OR rt.parked_at IS NOT NULL)
                     THEN rt.name END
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
           )
         ORDER BY CAST(cr.created_at AS INTEGER) DESC, cr.rowid DESC"
    );
    let mut stmt = conn.prepare(&conflict_sql)?;
    let resolving_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?)?;
    for (work_item_id, pr_url, revision_task_id, halted_name) in resolving_rows {
        if pr_by_id.get(work_item_id.as_str()).copied() == Some(pr_url.as_str()) {
            let entry = result.entry(work_item_id).or_default();
            if let Some(name) = halted_name {
                entry.halted_conflict_fix.get_or_insert(name);
                continue;
            }
            entry.has_active_conflict_resolution = true;
            if entry.active_conflict_revision_id.is_none() {
                entry.active_conflict_revision_id = revision_task_id;
            }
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
                       AND NOT (rt.status IN ('todo', 'active')
                                AND (NULLIF(rt.dispatch_failed_reason, '') IS NOT NULL
                                     OR rt.parked_at IS NOT NULL))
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
                       -- Only work started for this attempt or after it can
                       -- replace it. An older revision whose last run predates
                       -- the attempt repaired an earlier conflict, and a later
                       -- unrelated row update does not make it a replacement.
                       AND (CAST(rt.created_at AS INTEGER) >= CAST(cr.created_at AS INTEGER)
                            OR EXISTS (
                                SELECT 1 FROM work_executions later
                                 WHERE later.work_item_id = rt.id
                                   AND later.kind = 'revision_implementation'
                                   AND CAST(later.created_at AS INTEGER) >= CAST(cr.created_at AS INTEGER)))
                ),
                CASE WHEN own.status = 'blocked'
                          AND own.blocked_reason = '{retired}'
                          AND own.deleted_at IS NULL
                          AND own.archived_at IS NULL
                     THEN own.name END
           FROM conflict_resolutions cr
           LEFT JOIN tasks own ON own.id = cr.revision_task_id
          WHERE cr.work_item_id IN ({placeholders})
            AND cr.event_source NOT IN ('speculative_predicted', 'ci_merge_rebase')
            AND cr.status != 'deferred'
            AND cr.deferral_end_reason IS NULL
          ORDER BY CAST(cr.created_at AS INTEGER) DESC, cr.rowid DESC",
        retired = crate::BLOCKED_REASON_SPAWNING_ATTEMPT_RETIRED,
    );
    let mut stmt = conn.prepare(&stopped_sql)?;
    let stopped_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, bool>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?)?;
    let mut seen_latest_conflict: HashSet<String> = HashSet::new();
    for (work_item_id, pr_url, status, failure_reason, has_newer_revision, parked_fix_name) in stopped_rows {
        if pr_by_id.get(work_item_id.as_str()).copied() != Some(pr_url.as_str()) {
            continue;
        }
        if !seen_latest_conflict.insert(work_item_id.clone()) {
            continue;
        }
        let is_stopped = crate::merge_conflict_handoff::conflict_attempt_stopped(&status, failure_reason.as_deref());
        if has_newer_revision {
            // A replacement revision owns the repair even when the original
            // attempt ended. Queue eviction need not block the parent task.
            result.entry(work_item_id).or_default().has_active_conflict_resolution = true;
        } else if is_stopped {
            let entry = result.entry(work_item_id).or_default();
            if !entry.has_active_conflict_resolution {
                if let Some(revision_name) = parked_fix_name {
                    let attempt = crate::RetiredSpawningAttempt {
                        table: "conflict_resolutions",
                        attempt_id: String::new(),
                        status,
                        failure_reason: failure_reason.clone(),
                    };
                    entry.stopped_conflict_fix = Some(StoppedConflictFix {
                        revision_name,
                        outcome: attempt.outcome_label(),
                    });
                }
                entry.stopped_conflict_reason = Some(failure_reason.unwrap_or_default());
            }
        }
    }

    // 3. Current PR head SHA plus GitHub merge-queue dequeue cause, stored on
    //    the task independently of a Boss standing request and still mirrored
    //    on an active merge_intents row (`failed_checks` via
    //    last_dequeue_reason or fix_owed_since; `merge_conflict` via
    //    last_dequeue_reason).
    // Keep this head source identical to merge_popover::load_current_heads:
    // tasks.pr_head_sha, trimmed with blank values treated as absent.
    let (mut has_pr_head, mut has_dequeue_reason, mut has_dequeue_head) = (false, false, false);
    {
        let mut pragma = conn.prepare("PRAGMA table_info(tasks)")?;
        let cols = pragma.query_map([], |row| row.get::<_, String>(1))?;
        for col in cols {
            match col?.as_str() {
                "pr_head_sha" => has_pr_head = true,
                "github_dequeue_reason" => has_dequeue_reason = true,
                "github_dequeue_head_sha" => has_dequeue_head = true,
                _ => {}
            }
        }
    }
    if has_pr_head || has_dequeue_reason {
        let pr_head_expr = if has_pr_head {
            "NULLIF(TRIM(pr_head_sha), '')"
        } else {
            "NULL"
        };
        let dequeue_cols = match (has_dequeue_reason, has_dequeue_head) {
            (true, true) => "github_dequeue_pr_url, github_dequeue_reason, NULLIF(TRIM(github_dequeue_head_sha), '')",
            (true, false) => "github_dequeue_pr_url, github_dequeue_reason, NULL",
            (false, _) => "NULL, NULL, NULL",
        };
        let task_sql = format!(
            "SELECT id, {pr_head_expr}, {dequeue_cols}
             FROM tasks WHERE id IN ({placeholders})"
        );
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
    }
    if table_exists(conn, "ci_remediations")? {
        let rebounce_sql = format!(
            "SELECT cr.work_item_id, cr.pr_url, cr.head_sha_at_trigger, cr.before_commit_sha, t.pr_head_sha,
                    cr.failure_kind = 'merge_queue_rebounce', cr.status, cr.failure_reason,
                    EXISTS(SELECT 1 FROM trunk_merge_intents ti
                            WHERE ti.work_item_id = cr.work_item_id AND ti.status = 'active'
                              AND ti.last_trunk_state IN ('failed', 'pending_failure')
                              AND CAST(cr.created_at AS INTEGER) >= CAST(ti.last_trunk_state_at AS INTEGER))
             FROM ci_remediations cr
             JOIN tasks t ON t.id = cr.work_item_id
             WHERE cr.work_item_id IN ({placeholders})
               AND cr.status IN ('pending', 'running', 'failed', 'abandoned')
             ORDER BY CAST(cr.created_at AS INTEGER), cr.rowid"
        );
        let mut stmt = conn.prepare(&rebounce_sql)?;
        let rebounce_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, bool>(8)?,
            ))
        })?)?;
        for (
            id,
            pr_url,
            head_sha_at_trigger,
            before_commit_sha,
            pr_head_sha,
            is_rebounce,
            status,
            failure_reason,
            of_current_trunk_eviction,
        ) in rebounce_rows
        {
            if pr_by_id.get(id.as_str()).copied() != Some(pr_url.as_str()) {
                continue;
            }
            let trigger_head = crate::merge_queue_rebounce_pr_head(head_sha_at_trigger.trim());
            let live = matches!(status.as_str(), "pending" | "running");
            // A Trunk attempt is keyed by queue episode, not by PR head: a
            // live one counts, a finished one only for the standing eviction.
            let applies = if head_sha_at_trigger.starts_with("trunk:") {
                live || of_current_trunk_eviction
            } else {
                pr_head_sha
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none_or(|cur| {
                        cur == trigger_head || before_commit_sha.as_deref() == Some(head_sha_at_trigger.as_str())
                    })
            };
            if !applies {
                continue;
            }
            let entry = result.entry(id).or_default();
            if live {
                entry.has_live_ci_repair = true;
                entry.ci_repair_stopped = false;
                entry.has_github_ci_eviction |= is_rebounce;
            } else {
                // An attempt abandoned because something newer replaced it
                // records no stop.
                let superseded = status == "abandoned"
                    && crate::remediation_state::is_superseded_ci_abandon_reason(failure_reason.as_deref());
                entry.ci_repair_stopped = !superseded && !entry.has_live_ci_repair;
            }
        }
    }

    // Open engine-filed attentions that conclude no automated queue CI repair
    // is running: a stalled Trunk resubmit after the wait threshold, or a queue
    // CI contract capture error that asks the person to fix config or access.
    // Neither is resolved by the engine, so each one stops only the episode it
    // was last raised in: a later request, rejection or repair attempt retires
    // it until it is raised again. A live repair attempt also takes precedence.
    let stalled_kind = boss_engine_storage_values::attention_kinds::TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND;
    let contract_kind = boss_engine_storage_values::attention_kinds::QUEUE_CI_CONTRACT_ERROR_ATTENTION_KIND;
    let open_stop = format!(
        "a.work_item_id IN ({placeholders})
           AND a.status = 'open'
           AND a.kind IN ('{stalled_kind}', '{contract_kind}')"
    );
    // Most boards have no such item, so look before probing the schema for
    // what would retire one.
    let any_open_stop = table_exists(conn, "work_attention_items")?
        && conn.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM work_attention_items a WHERE {open_stop})"),
            params_from_iter(ids.iter().copied()),
            |row| row.get::<_, bool>(0),
        )?;
    if any_open_stop {
        let raised = if table_has_column(conn, "work_attention_items", "last_raised_at")? {
            "CAST(COALESCE(NULLIF(TRIM(a.last_raised_at), ''), a.created_at) AS INTEGER)"
        } else {
            "CAST(a.created_at AS INTEGER)"
        };
        let mut newer_episode = vec![format!(
            "SELECT 1 FROM trunk_merge_intents ti
              WHERE ti.work_item_id = a.work_item_id
                AND ti.status = 'active'
                AND (CAST(ti.created_at AS INTEGER) > {raised}
                     OR (ti.last_trunk_state IN ('failed', 'pending_failure')
                         AND CAST(ti.last_trunk_state_at AS INTEGER) > {raised}))"
        )];
        if table_exists(conn, "merge_intents")? {
            newer_episode.push(format!(
                "SELECT 1 FROM merge_intents mi
                  WHERE mi.work_item_id = a.work_item_id
                    AND mi.status = 'active'
                    AND CAST(mi.created_at AS INTEGER) > {raised}"
            ));
        }
        if table_has_column(conn, "tasks", "github_dequeue_at")? {
            newer_episode.push(format!(
                "SELECT 1 FROM tasks dq WHERE dq.id = a.work_item_id AND dq.github_dequeue_at > {raised}"
            ));
        }
        if table_exists(conn, "ci_remediations")? {
            newer_episode.push(format!(
                "SELECT 1 FROM ci_remediations later
                  WHERE later.work_item_id = a.work_item_id
                    AND CAST(later.created_at AS INTEGER) > {raised}"
            ));
        }
        let newer_episode: String = newer_episode
            .iter()
            .map(|marker| format!(" AND NOT EXISTS ({marker})"))
            .collect();
        let attention_sql =
            format!("SELECT a.work_item_id FROM work_attention_items a WHERE {open_stop}{newer_episode}");
        let mut stmt = conn.prepare(&attention_sql)?;
        let stopped_ids =
            collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| row.get::<_, String>(0))?)?;
        for id in stopped_ids {
            let entry = result.entry(id).or_default();
            if !entry.has_live_ci_repair {
                entry.ci_repair_stopped = true;
            }
        }
    }

    // In-flight revisions on the chain, including ones omitted from the
    // current board slice. Same todo/active rule as `has_in_progress_revision`.
    let rev_sql = descendants_rev_sql(&placeholders);
    let mut stmt = conn.prepare(&rev_sql)?;
    let rev_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?)?;
    for (root_id, name, status, id) in rev_rows {
        let label = if status == "active" { "running" } else { "queued" };
        record_active_revision(result.entry(root_id).or_default(), &id, &name, label);
    }

    Ok(result)
}

/// SQL for finding in-flight descendant revisions of `placeholders` root ids.
///
/// Carries `dispatch_failed_reason` and `parked_at` inside `descendants`
/// (avoiding a final `JOIN tasks t ON t.id = d.id` that SQLite's planner can
/// drive by scanning `tasks` when table statistics are present) and uses
/// `CROSS JOIN` in the recursive step so SQLite always drives from
/// `descendants` into `idx_tasks_parent_kind_id`.
pub(crate) fn descendants_rev_sql(placeholders: &str) -> String {
    format!(
        "WITH RECURSIVE descendants(root_id, id, kind, name, status, dispatch_failed_reason, parked_at, depth) AS (
            SELECT id, id, kind, name, status, dispatch_failed_reason, parked_at, 0 FROM tasks WHERE id IN ({placeholders})
            UNION ALL
            SELECT d.root_id, t.id, t.kind, t.name, t.status, t.dispatch_failed_reason, t.parked_at, d.depth + 1
              FROM descendants d CROSS JOIN tasks t ON t.parent_task_id = d.id
             WHERE t.kind = 'revision' AND t.deleted_at IS NULL AND t.archived_at IS NULL
               AND t.archived_by IS NULL AND d.depth < 20
         )
         SELECT d.root_id, d.name, d.status, d.id FROM descendants d
          WHERE d.kind = 'revision' AND d.status IN ('todo', 'active')
            AND NULLIF(d.dispatch_failed_reason, '') IS NULL AND d.parked_at IS NULL"
    )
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

/// Whether the next step under a standing merge request is the engine's, and
/// if so what the card says. `None` leaves the decision to the rules for
/// requests the engine does not own, including every durable stop record.
fn engine_owned_next_step(task: &Task, signals: &MergeBlockingSignals) -> Option<MergeBlockingState> {
    let trunk = signals.trunk_intent.as_ref().filter(|i| i.status == "active");
    let request = task.merge_intent.as_ref().filter(|intent| intent.is_active());
    if trunk.is_none() && request.is_none() {
        return None;
    }
    if !signals.engine_owns_conflicts {
        return review_fix_owner_hold(task, false, signals.non_holding_projected_question);
    }
    let trunk_state = trunk.and_then(|i| i.last_trunk_state.as_deref());
    let live_github_submission = task
        .merge_queue_state
        .as_deref()
        .is_some_and(|state| state != RESOLVING_MERGE_CONFLICT);
    let queue_eviction = !live_github_submission && signals.has_github_ci_eviction;

    // A conflict comes first: nothing else can be fixed until it is resolved.
    let conflict_under_request = task.pr_mergeable_state.as_deref() == Some("conflicting")
        || task.blocked_reason.as_deref() == Some("merge_conflict")
        || trunk_state == Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
        || (signals.has_github_conflict_eviction && !live_github_submission);
    let owed = signals.owed_conflict_fix.as_ref().filter(|_| !live_github_submission);
    if let Some(owed) = owed {
        if let Some(reason) = owed.declined_reason.as_deref() {
            return Some(unresolvable_conflict(reason));
        }
        if owed.stopped_attempt_reason.is_none() {
            return Some(resolving_conflict(true, None));
        }
    }
    if conflict_under_request || owed.is_some() {
        if let Some(fix) = signals.stopped_conflict_fix.as_ref() {
            return Some(stopped_conflict_fix(fix));
        }
        return Some(match signals.stopped_conflict_reason.as_deref() {
            Some(reason) if !crate::merge_conflict_handoff::conflict_attempt_will_be_retried(Some(reason)) => {
                stopped_conflict_because(task, reason)
            }
            _ => resolving_conflict(true, None),
        });
    }

    // Failing checks. A queue rejection is the engine's as soon as it is
    // recorded: declining the fix ends the request (GitHub) or retires the
    // intent (Trunk), and an attempt that ends badly records a stop. A declined
    // pull-request check fix leaves no such mark, so that counts only while a
    // repair actually exists.
    let owed_by_trunk_queue = matches!(trunk_state, Some("failed" | "pending_failure"));
    let checks_failing = queue_eviction
        || owed_by_trunk_queue
        || task.ci_required_state.as_deref() == Some("fail")
        || task.blocked_reason.as_deref() == Some("ci_failure");
    let under_repair = signals.has_live_ci_repair || task.has_in_progress_ci_fix_revision;
    let owed_by_github_queue = request.is_some() && queue_eviction;
    let stopped = signals.ci_repair_stopped
        || task.blocked_reason.as_deref() == Some("ci_failure_exhausted")
        || task.in_revision_blocked_only
        || request.is_some_and(|intent| {
            intent.reason.as_deref() == Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
        });
    let owed_by_queue = owed_by_github_queue || owed_by_trunk_queue;
    if !stopped && (owed_by_queue || (checks_failing && under_repair)) {
        return Some(repairing_checks(owed_by_queue || queue_eviction));
    }
    review_fix_owner_hold(task, !stopped, signals.non_holding_projected_question)
}

/// Card holds remain visible even when automatic repair ownership is disabled.
fn review_fix_owner_hold(
    task: &Task,
    engine_can_repair: bool,
    non_holding_projected_question: bool,
) -> Option<MergeBlockingState> {
    let question_holds = task.operator_question.is_some() && !non_holding_projected_question;
    if task.merge_intent.as_ref().is_some_and(|intent| {
        intent.is_active()
            && matches!(
                intent.reason.as_deref(),
                Some(
                    boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX
                        | boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW
                )
            )
    }) {
        let repairable =
            engine_can_repair && matches!(task.blocked_reason.as_deref(), Some("ci_failure" | "merge_conflict"));
        if repairable && !question_holds {
            return Some(repairing_checks(false));
        }
        let (detail, action) = if question_holds {
            (
                "An open question on this card needs your answer before Boss can check the review fix and continue the merge request.",
                "Answer the question on the card, or open the pull request to inspect it.",
            )
        } else if task.status == boss_protocol::TaskStatus::Blocked || task.blocked_reason.is_some() {
            (
                "This card is blocked, so Boss cannot check the review fix or continue the merge request yet.",
                "Resolve the issue on the card, or open the pull request to inspect it.",
            )
        } else if let Some(detail) = task
            .merge_intent
            .as_ref()
            .and_then(|i| i.detail.as_deref())
            .filter(|d| *d == crate::merge_intent_continuation::REVIEW_FIX_UNCHANGED_DETAIL)
        {
            (
                detail,
                "Open the review findings and push an authored fix, or request a fresh AI review of the pull request.",
            )
        } else {
            let detail = task
                .merge_intent
                .as_ref()
                .and_then(|i| i.detail.as_deref())
                .filter(|d| crate::merge_intent_continuation::is_review_fix_hold(d))?;
            return Some(MergeBlockingState {
                kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
                badge_label: "held for review fix".to_owned(),
                tooltip: detail.to_owned(),
                status_line: detail.to_owned(),
                next_actor: Some(NEXT_ACTOR_BOSS.to_owned()),
                next_step: Some("Boss will check again when the outstanding review or repair completes.".to_owned()),
                popover_title: Some("Merge: held for review fix".to_owned()),
                conflict_fix_failed: false,
                active_revision_id: None,
            });
        };
        return Some(MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
            badge_label: "needs attention".to_owned(),
            tooltip: format!("{detail}\n{action}"),
            status_line: detail.to_owned(),
            next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
            next_step: Some(action.to_owned()),
            popover_title: Some("Merge: needs attention".to_owned()),
            conflict_fix_failed: false,
            active_revision_id: None,
        });
    }
    None
}

/// `queue_rejected` is false when only the pull request's own checks failed,
/// so the card must not say anything about a merge queue.
fn repairing_checks(queue_rejected: bool) -> MergeBlockingState {
    let (kind, badge_label) = if queue_rejected {
        (MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI, "Queue rejected: CI")
    } else {
        (MERGE_BLOCKING_KIND_REPAIRING_CHECKS, "Fixing checks")
    };
    let status_line = "Boss is repairing the failing checks".to_owned();
    let next_step = "Nothing for you to do: Boss will retry the merge once the checks pass.".to_owned();
    MergeBlockingState {
        kind: kind.to_owned(),
        badge_label: badge_label.to_owned(),
        tooltip: format!("{status_line}. Your merge request stands.\n{next_step}"),
        status_line,
        next_actor: Some(NEXT_ACTOR_BOSS.to_owned()),
        next_step: Some(next_step),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

/// Whether the engine is resolving a conflict under a standing request, which
/// comes before anything that can be done about the checks.
pub(crate) fn engine_resolves_conflict_first(task: &Task) -> bool {
    // The next step tells the two apart: a Trunk request has no
    // `merge_intent` on the card, only the wording of a standing request.
    task.merge_blocking_state.as_ref().is_some_and(|state| {
        state.kind == MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
            && state.next_step == resolving_conflict(true, None).next_step
    })
}

/// Whether [`engine_owned_next_step`] decided the engine is repairing the
/// checks for this card's standing request.
pub(crate) fn engine_repairs_checks(task: &Task) -> bool {
    task.merge_blocking_state.as_ref().is_some_and(|state| {
        matches!(
            state.kind.as_str(),
            MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI | MERGE_BLOCKING_KIND_REPAIRING_CHECKS
        ) && state.next_actor.as_deref() == Some(NEXT_ACTOR_BOSS)
    })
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
        .is_some_and(|state| !matches!(state, RESOLVING_MERGE_CONFLICT | super::merge_intent_board::REQUESTED));

    // A halted conflict fix with no other repair to replace it is waiting, not
    // running, even while the card still records `resolving_conflicts`.
    if let Some(name) = signals.and_then(|s| s.halted_conflict_fix.as_deref())
        && !has_active_conflict_resolution
        && (task.pr_mergeable_state.as_deref() != Some("mergeable")
            || is_conflict_blocked
            || has_github_conflict_eviction
            || task.merge_queue_state.as_deref() == Some(RESOLVING_MERGE_CONFLICT))
    {
        return Some(halted_conflict_fix(name));
    }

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
            return Some(waiting_after_conflict(
                task,
                signals.is_some_and(|s| s.review_admission_pending),
                !signals.is_some_and(|s| s.review_waiting_switched_off),
            ));
        }
        let standing_request = has_active_trunk_intent
            || task
                .merge_intent
                .as_ref()
                .is_some_and(|i| i.status == MERGE_INTENT_ACTIVE)
            || task.merge_queue_state.as_deref() == Some(RESOLVING_MERGE_CONFLICT);
        let active_revision_id = signals.and_then(|s| {
            s.active_conflict_revision_id
                .clone()
                .or_else(|| s.active_revisions.first().map(|r| r.id.clone()))
        });
        return Some(resolving_conflict(standing_request, active_revision_id));
    }

    if let Some(state) = signals.and_then(|signals| engine_owned_next_step(task, signals)) {
        return Some(state);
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
        } else if trunk.status == TRUNK_INTENT_STATUS_REPAIR_DECLINED && !live_github_submission {
            if is_pr_conflicting || is_conflict_blocked {
                return Some(queue_rejected_conflict());
            }
            return Some(queue_rejected_ci());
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
    //
    // A conflict-fix revision parked after its attempt failed is the one
    // thing that resumes the repair, so retry-via-merge outranks the
    // generic eviction advice.
    if let Some(fix) = signals.and_then(|s| s.stopped_conflict_fix.as_ref())
        && (is_pr_conflicting || is_conflict_blocked || (has_github_conflict_eviction && !live_github_submission))
    {
        return Some(stopped_conflict_fix(fix));
    }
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

    // 4. Standing merge request awaiting owner confirmation on the current
    //    head, or ended standing merge request that needs attention on this card.
    //    A lapsed hand removal is informational: the PR is mergeable again and
    //    the person can merge when ready. It must not demote Ready.
    //    When the PR head has moved past `decided_head_sha` and a later check
    //    covers the current head, stop gating/alarming on the stale head.
    //    Otherwise, when the head moved without a covering check yet, say which
    //    older head the warning applies to.
    //    When Boss is actively working on the next step (e.g. a findings
    //    revision or re-review is queued/running), project `merge_paused` with
    //    `next_actor = "boss"`; otherwise project `merge_blocked` with
    //    `next_actor = "human"`.
    if let Some(intent) = task.merge_intent.as_ref() {
        let current_head_raw = signals.and_then(|s| s.pr_head_sha.as_deref());
        let current_head = current_head_raw.map(str::trim).filter(|s| !s.is_empty());
        let decision_head = intent
            .decided_head_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                intent
                    .approved_head_sha
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let head_moved_past_decision = matches!(
            (decision_head, current_head),
            (Some(decided), Some(current)) if !same_head_sha(decided, current)
        );
        let awaiting_owner_on_current_head = intent.is_active()
            && intent.reason.as_deref() == Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
            && !head_moved_past_decision
            && !is_pr_conflicting
            && !is_conflict_blocked;
        if awaiting_owner_on_current_head {
            let detail = intent
                .detail
                .clone()
                .unwrap_or_else(|| "Merge request needs attention".to_owned());
            let next_step = "Your action: confirm or decline the merge decision.".to_owned();
            return Some(MergeBlockingState {
                kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
                badge_label: "Merge blocked".to_owned(),
                tooltip: format!("{detail}\n{next_step}"),
                status_line: detail,
                next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
                next_step: Some(next_step),
                popover_title: None,
                conflict_fix_failed: false,
                active_revision_id: None,
            });
        }
        if intent.is_active()
            && intent.reason.as_deref() == Some("waiting_for_main_snapshot")
            && !is_pr_conflicting
            && !is_conflict_blocked
        {
            let detail = intent
                .detail
                .clone()
                .unwrap_or_else(|| "Boss is checking the rebase against main.".into());
            let next_step = "Nothing for you to do: Boss will retry collecting the main snapshot.".to_owned();
            return Some(MergeBlockingState {
                kind: MERGE_BLOCKING_KIND_MERGE_PAUSED.into(),
                badge_label: "Checking rebase".into(),
                tooltip: format!("{detail}\n{next_step}"),
                status_line: detail,
                next_actor: Some(NEXT_ACTOR_BOSS.into()),
                next_step: Some(next_step),
                popover_title: Some("Merge: checking rebase".into()),
                conflict_fix_failed: false,
                active_revision_id: None,
            });
        }
        let head_scoped_needs_review = intent.status == MERGE_INTENT_NEEDS_REVIEW
            && matches!(
                intent.reason.as_deref(),
                Some(
                    boss_protocol::MERGE_INTENT_REASON_CI_FIX_DECLINED
                        | boss_protocol::MERGE_INTENT_REASON_OWNER_DECLINED
                        | boss_protocol::MERGE_INTENT_REASON_RESOLUTION_STOPPED
                        | boss_protocol::MERGE_INTENT_REASON_NO_DECISION
                        | boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION
                        | boss_protocol::MERGE_INTENT_REASON_REMERGE_REFUSED
                        | boss_protocol::MERGE_INTENT_REASON_REMERGE_LIMIT
                )
            );
        if matches!(
            intent.status.as_str(),
            MERGE_INTENT_NEEDS_REVIEW | MERGE_INTENT_LAPSED | MERGE_INTENT_INVALIDATED
        ) && (!head_scoped_needs_review || !head_moved_past_decision)
            && ended_intent_applies_to_current_state(task, intent, current_head_raw)
        {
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
                let active_revisions = signals.map(|s| s.active_revisions.as_slice()).unwrap_or_default();
                let has_active_revision =
                    (task.has_in_progress_revision && !task.in_revision_blocked_only) || !active_revisions.is_empty();
                let is_rereview_pending = task.ai_reviewing
                    || matches!(task.ai_review_state.as_deref(), Some("reviewing" | "review_queued"))
                    || task.review_blocked_category.as_deref() == Some("review_readmission_pending");
                if let Some(conflict_state) = current_conflict_over_ended_intent(
                    task,
                    has_active_trunk_intent,
                    Some(intent),
                    has_active_revision,
                    is_rereview_pending,
                ) {
                    return Some(match conflict_state {
                        ConflictResolutionState::Deferred => deferred_conflict(),
                        ConflictResolutionState::NeedsAttention => conflict(),
                    });
                }
                let mut state = resolve_ended_merge_intent(task, intent, active_revisions);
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
    active_revisions: &[ActiveRevisionSummary],
) -> MergeBlockingState {
    let has_active_revision =
        (task.has_in_progress_revision && !task.in_revision_blocked_only) || !active_revisions.is_empty();
    let is_rereview_pending = task.ai_reviewing
        || matches!(task.ai_review_state.as_deref(), Some("reviewing" | "review_queued"))
        || task.review_blocked_category.as_deref() == Some("review_readmission_pending");

    if intent.status != MERGE_INTENT_NEEDS_REVIEW && is_rereview_pending && !has_active_revision {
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
            next_actor: Some(NEXT_ACTOR_BOSS.to_owned()),
            next_step: Some(next_step),
            popover_title: Some("Merge paused: re-review pending".to_owned()),
            conflict_fix_failed: false,
            active_revision_id: None,
        };
    }

    if has_active_revision {
        let status = crate::merge_popover::resolve_ended_intent(task, intent, None, "attention");
        let work = revision_work(active_revisions).unwrap_or_else(|| "A revision is running".into());
        let status_line = status
            .detail
            .lines()
            .next()
            .unwrap_or("The merge request ended.")
            .to_owned();
        let next_step = if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION) {
            format!("{work}; wait for the updated pull request and its review, then request the merge again.")
        } else {
            let action = status
                .detail
                .split_once('\n')
                .map(|(_, action)| action)
                .unwrap_or("Check the pull request, then request the merge again.");
            format!("{work}. {action}")
        };
        return MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned(),
            badge_label: "Merge paused".to_owned(),
            tooltip: format!("{status_line}\n{next_step}"),
            status_line,
            next_actor: Some(NEXT_ACTOR_BOSS.to_owned()),
            next_step: Some(next_step),
            popover_title: Some("Merge paused: revision in progress".to_owned()),
            conflict_fix_failed: false,
            active_revision_id: None,
        };
    }

    if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_BLOCKED)
        && !crate::merge_popover::ended_request_still_blocked(task)
    {
        let status = crate::merge_popover::resolve_ended_intent(task, intent, None, "pending");
        return MergeBlockingState {
            kind: MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned(),
            badge_label: "Request merge again".to_owned(),
            status_line: status.summary.clone(),
            tooltip: status.detail,
            next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
            next_step: Some("Your action: request the merge again when ready.".to_owned()),
            popover_title: Some(status.summary),
            conflict_fix_failed: false,
            active_revision_id: None,
        };
    }

    let (popover_title, status_line, next_step) = if intent.status == MERGE_INTENT_NEEDS_REVIEW {
        let next_step = if intent.is_ci_budget_exhausted() {
            "Your action: fix the failing checks or grant another CI-fix attempt, then request the merge again."
                .to_owned()
        } else {
            "Your action: open the merge status details or pull request to inspect the changes, then accept them and request the merge again or request a revision."
                .to_owned()
        };
        (
            "Merge blocked: review needed",
            intent
                .detail
                .clone()
                .filter(|detail| !detail.trim().is_empty())
                .unwrap_or_else(|| {
                    "Review before merging: automatic merge review paused this pull request without recorded details."
                        .to_owned()
                }),
            next_step,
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
                let summary = if intent
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("the automatic review asked for changes"))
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
                REVIEW_AND_MERGE_STEP.to_owned(),
            ),
        }
    };

    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_MERGE_BLOCKED.to_owned(),
        badge_label: "Merge blocked".to_owned(),
        tooltip: format!("{status_line}\n{next_step}"),
        status_line,
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some(next_step),
        popover_title: Some(popover_title.to_owned()),
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

/// A stopped conflict whose conflict-fix revision is parked: requesting merge
/// again re-dispatches that revision.
fn stopped_conflict_fix(fix: &StoppedConflictFix) -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict — fix failed".to_owned(),
        status_line: "Automatic conflict fix failed".to_owned(),
        tooltip: format!(
            "Automatic conflict fix failed ({}) on “{}”.",
            fix.outcome, fix.revision_name
        ),
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: request merge to retry the conflict fix.".to_owned()),
        popover_title: None,
        conflict_fix_failed: true,
        active_revision_id: None,
    }
}

/// Generic step for a merge request that ended for a reason without its own.
pub(crate) const REVIEW_AND_MERGE_STEP: &str = "Your action: review the pull request and merge again.";

/// Marks the state for a conflict fix that is parked or failed to dispatch.
pub(crate) const HALTED_CONFLICT_FIX_TITLE: &str = "Conflict fix stopped";

fn halted_conflict_fix(revision_name: &str) -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict — fix stopped".to_owned(),
        status_line: "Automatic conflict fix is stopped".to_owned(),
        tooltip: format!("The conflict fix “{revision_name}” is stopped and nothing is running it."),
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: open the conflict fix and resolve why it stopped.".to_owned()),
        popover_title: Some(HALTED_CONFLICT_FIX_TITLE.to_owned()),
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

/// [`stopped_conflict`] under a standing request. The card need not be
/// blocked (a queue rejection leaves it in review), so the stopped attempt's
/// own reason stands in for a missing blocked detail.
fn stopped_conflict_because(task: &Task, reason: &str) -> MergeBlockingState {
    let mut state = stopped_conflict(task);
    let has_detail = task.blocked_detail.as_deref().is_some_and(|d| !d.trim().is_empty());
    if !has_detail && !reason.is_empty() {
        state.tooltip = format!(
            "Automatic conflict fix stopped: {}.",
            crate::merge_conflict_merging::human_reason(reason)
        );
    }
    state
}

/// The engine cannot resolve this conflict. `reason` says why, in words
/// written for the person.
fn unresolvable_conflict(reason: &str) -> MergeBlockingState {
    let reason = reason.trim().trim_end_matches('.');
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict — fix failed".to_owned(),
        status_line: format!("Boss couldn't resolve the merge conflict: {reason}"),
        tooltip: format!("Boss couldn't resolve this merge conflict automatically: {reason}."),
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some(
            "Your action: resolve the conflict on the pull request, or request merge to try the automatic fix again."
                .to_owned(),
        ),
        popover_title: None,
        conflict_fix_failed: true,
        active_revision_id: None,
    }
}

fn stopped_conflict(task: &Task) -> MergeBlockingState {
    let tooltip = task
        .blocked_detail
        .as_deref()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "Automatic conflict fix failed after repeated attempts.".to_owned());
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict — fix failed".to_owned(),
        status_line: "Automatic conflict fix failed".to_owned(),
        tooltip,
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: request merge to retry the conflict fix.".to_owned()),
        popover_title: None,
        conflict_fix_failed: true,
        active_revision_id: None,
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
/// Production callers supply the current `tasks.pr_head_sha` and compare it
/// directly with `decided_head_sha`. Without a head, the conservative fallback
/// preserves merge-blocked and merge-paused projections and treats a review of
/// `approved_head_sha` as the pre-repair baseline, not a review of the repair.
pub(crate) fn ended_intent_suppressed(
    task: &Task,
    intent: &boss_protocol::MergeIntent,
    current_head: Option<&str>,
) -> bool {
    if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_BLOCKED) {
        // A new head does not reactivate the request that ended on a blocker.
        return false;
    }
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
        None => {
            if task.merge_blocking_state.as_deref().is_some_and(|blocking| {
                matches!(
                    blocking.kind.as_str(),
                    MERGE_BLOCKING_KIND_MERGE_BLOCKED | MERGE_BLOCKING_KIND_MERGE_PAUSED
                )
            }) {
                return false;
            }
            task.last_reviewed_sha
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some_and(|reviewed| {
                    let is_pre_repair_baseline = intent
                        .approved_head_sha
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_some_and(|approved| same_head_sha(approved, reviewed));
                    !is_pre_repair_baseline
                        && !same_head_sha(decided, reviewed)
                        && later_check_covers_current_head(task, reviewed)
                })
        }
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
                crate::AI_REVIEW_STATE_REVIEWED_ALL_CLEAR
                    | crate::AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
                    | crate::AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS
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

fn waiting_after_conflict(task: &Task, admission_pending: bool, waiting_in_ready: bool) -> MergeBlockingState {
    let revision_in_flight = task.has_in_progress_revision && !task.in_revision_blocked_only;
    let review_in_flight =
        task.ai_reviewing || matches!(task.ai_review_state.as_deref(), Some("reviewing" | "review_queued"));
    let repair_in_flight = revision_in_flight || review_in_flight || admission_pending;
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
            && !crate::review_section::would_be_ready_without_queue_rejection(task, waiting_in_ready))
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
            next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
            next_step: Some(format!("Your action: {action}")),
            popover_title: None,
            conflict_fix_failed: false,
            active_revision_id: None,
        };
    }
    let status = if revision_in_flight || review_in_flight {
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
        next_actor: Some(NEXT_ACTOR_BOSS.to_owned()),
        next_step: Some("Boss will request the merge again when the repaired pull request is ready.".to_owned()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

fn resolving_conflict(standing_request: bool, active_revision_id: Option<String>) -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned(),
        badge_label: "Resolving conflict".to_owned(),
        status_line: "Resolving merge conflict".to_owned(),
        tooltip: "Boss is handling this merge conflict automatically.".to_owned(),
        next_actor: Some(NEXT_ACTOR_BOSS.to_owned()),
        next_step: Some(if standing_request {
            "Nothing for you to do: Boss will retry the merge after the automatic resolution passes checks and review."
        } else {
            "Boss is resolving the conflict automatically."
        }.to_owned()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id,
    }
}

fn conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_CONFLICT.to_owned(),
        badge_label: "Conflict".to_owned(),
        status_line: "Pull request has merge conflicts".to_owned(),
        tooltip: "This pull request has merge conflicts with its base branch.".to_owned(),
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: request merge so Boss can resolve the conflict.".to_owned()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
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
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: request a merge when you are ready for Boss to resolve conflicts.".to_owned()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

fn queue_rejected(status_line: &str, tooltip: &str, next_step: &str) -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED.to_owned(),
        badge_label: "Queue rejected".to_owned(),
        status_line: status_line.to_owned(),
        tooltip: tooltip.to_owned(),
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some(next_step.to_owned()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

fn queue_rejected_conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT.to_owned(),
        badge_label: "Queue rejected: conflict".to_owned(),
        status_line: "Merge queue rejected due to a merge conflict".to_owned(),
        tooltip: "The merge queue rejected this pull request because of a merge conflict.".to_owned(),
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: request merge so Boss can resolve the conflict.".to_owned()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

fn queue_rejected_ci() -> MergeBlockingState {
    MergeBlockingState {
        kind: MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI.to_owned(),
        badge_label: "Queue rejected: CI".to_owned(),
        status_line: "Merge queue rejected due to failing checks".to_owned(),
        tooltip: "The merge queue evicted this pull request because required checks failed.".to_owned(),
        next_actor: Some(NEXT_ACTOR_HUMAN.to_owned()),
        next_step: Some("Your action: fix the failing checks and merge again.".to_owned()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }
}

#[cfg(test)]
#[path = "merge_blocking_tests.rs"]
mod tests;
