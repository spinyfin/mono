//! `merge_intents`: a person's standing request to merge a work item's PR.
//!
//! `github_merge_intents` and `trunk_merge_intents` each track one submission
//! to a merge mechanism and are retired when that submission leaves the
//! queue. This table records the request behind those submissions, so it
//! survives a failed attempt: the row stays `active` while CI is fixed or a
//! conflict is resolved, and ends only on one of the events below.
//!
//! # What ends an intent
//!
//! Two triggers on `tasks` end the active intent in the same statement that
//! changes the card, so no writer of those columns can leave one standing:
//!
//! | Write to `tasks` | Status | Reason |
//! | --- | --- | --- |
//! | soft delete | `closed` | `task_deleted` |
//! | `pr_url` changes | `withdrawn` | `pr_rebound` |
//! | status becomes `done` / `archived` | `closed` | `task_finished` |
//! | status becomes anything but `in_review` / `blocked` | `withdrawn` | `moved_out_of_review` |
//! | `parked_at` is stamped | `invalidated` | `parked` |
//! | `review_required_state` becomes `changes_requested` | `invalidated` | `changes_requested` |
//! | blocked for a reason no automatic fix owns | `invalidated` | `blocked` |
//! | a revision that is not a CI fix or conflict resolution is inserted | `invalidated` | `non_remediation_revision` |
//! | an automatic-origin request sees any revision, including a CI or conflict fix | `invalidated` | `non_remediation_revision` |
//! | an automatic-origin request sees the PR head move | `invalidated` | `changed_outside_remediation` |
//!
//! Human and unknown-origin requests keep the repair continuation above.
//! Automatic-origin rows never inherit a later head or a repair revision;
//! missing origin on a legacy row is unknown, never automatic.
//!
//! `blocked: ci_failure` and `merge_conflict` are the engine fixing what
//! ended the merge attempt, so they keep the intent. Exhausted automatic CI
//! fixes explicitly pause it with an explanation in the blocking transaction.
//! The merge poller ends it as `merged` when it observes the merge, before
//! the card moves to `done` (see `retire_github_merge_intent`); a newer
//! request supersedes it; and a repaired, ready head continues the same
//! request. A decision requiring review ends it with [`WorkDb::end_merge_intent`].
//! A failed-checks dequeue that will not mint a CI fix (maintenance off,
//! budget spent or zero, a human suppression, or an existing attempt for
//! the same merge-queue episode) ends the intent immediately rather than
//! leave it standing for a fix that never starts. Budget-spent queue
//! declines use `queue_ci_budget_exhausted`; the other declines use
//! `no_decision`.
//!
//! The user can also take a request back, by dragging a held card from
//! Merging to Review: [`WorkDb::withdraw_merge_request`] ends it as
//! `withdrawn` / `withdrawn_by_user` and calls off its submissions.
//!
//! When the item is mergeable again the engine either requests the merge
//! again under the same request ([`WorkDb::record_merge_intent_rearm`]) or
//! ends the request with the reason; `boss_engine::merge_intent` decides.
//!
//! # What the card shows
//!
//! `card_merge_intents` exposes at most one row per work item, the one with
//! `on_card = 1`, as the JSON `Task::merge_intent` deserialises. An intent
//! that ended needing attention stays on the card until the person acts on
//! it: the card leaves review, is bound to another PR, or a merge is
//! requested again. A later revision or a moved PR head does not take it
//! off, because the request is still gone and the person still has to ask
//! again.
//!
//! # Tracing
//!
//! Most endings are made by the triggers above, which cannot log. Every
//! ended row therefore carries `traced_at`, and
//! [`WorkDb::trace_ended_merge_intents`] logs each ending once, whoever made
//! it.

use crate::*;
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_CLOSED, MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED, MERGE_INTENT_MERGED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_BLOCKED, MERGE_INTENT_REASON_CHANGES_REQUESTED,
    MERGE_INTENT_REASON_CI_FIX_DECLINED, MERGE_INTENT_REASON_MERGED, MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW,
    MERGE_INTENT_REASON_NEW_REQUEST, MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_INTENT_REASON_PARKED,
    MERGE_INTENT_REASON_PR_REBOUND, MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MERGE_INTENT_REASON_TASK_DELETED,
    MERGE_INTENT_REASON_TASK_FINISHED, MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX, MERGE_INTENT_SUPERSEDED,
    MERGE_INTENT_WITHDRAWN, MergeIntent, TaskKind,
};

pub(crate) const MIGRATION_ID: &str = "20261118_2035_merge_intents";

/// A person asked for this merge. Existing writers stamp this.
pub const MERGE_INTENT_ORIGIN_HUMAN: &str = "human";
/// An accepted automatic decision asked for this merge. Requires `decision_id`.
pub const MERGE_INTENT_ORIGIN_AUTOMATIC: &str = "automatic";
/// Legacy rows from before origin existed. Treated like human for continuation.
pub const MERGE_INTENT_ORIGIN_UNKNOWN: &str = "unknown";

/// The row as the JSON `MergeIntent` deserialises. Shared by the card view
/// and every read here, so a row is never mapped two different ways.
const INTENT_JSON: &str = "json_object(
    'id', id, 'work_item_id', work_item_id, 'pr_url', pr_url, 'status', status,
    'approved_head_sha', approved_head_sha, 'decided_head_sha', decided_head_sha,
    'reason', reason, 'detail', detail, 'automatic_merges', automatic_merges,
    'requested_at', created_at, 'ended_at', ended_at)";

fn retry_intent_json() -> String {
    INTENT_JSON.replacen(
        "'requested_at'",
        "'retry_at', CASE WHEN status = 'active' AND detail LIKE '%; Boss will retry automatically'
         THEN (SELECT next_retry_at FROM merge_github_retries WHERE intent_id = merge_intents.id) END,
         'requested_at'",
        1,
    )
}

fn with_head_bounce(json: String) -> String {
    json.replacen("'requested_at'", "'head_bounce', json(head_bounce), 'requested_at'", 1)
}

/// Refresh the persisted card projection for structured retry deadlines.
pub(crate) fn migrate_retry_display(conn: &Connection) -> Result<()> {
    let intent_json = retry_intent_json();
    let intent_json = if crate::schema_init::table_has_column(conn, "merge_intents", "head_bounce")? {
        with_head_bounce(intent_json)
    } else {
        intent_json
    };
    conn.execute_batch(&format!(
        "UPDATE merge_intents SET detail = substr(detail, 1, instr(detail, '; Boss will retry at ') - 1)
             || '; Boss will retry automatically'
         WHERE status = 'active' AND detail LIKE '%; Boss will retry at %'
             AND EXISTS (SELECT 1 FROM merge_github_retries WHERE intent_id = merge_intents.id);
         DROP VIEW IF EXISTS card_merge_intents;
         CREATE VIEW card_merge_intents AS
         SELECT work_item_id, {intent_json} AS view_json FROM merge_intents WHERE on_card = 1;"
    ))?;
    Ok(())
}

/// `blocked_reason` values that mean the engine is fixing what ended the
/// merge attempt. Any other block is not an automatic fix's to clear.
pub(crate) const REMEDIATION_BLOCKED_REASONS: &str = "'merge_conflict', 'ci_failure', 'ci_failure_exhausted'";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS merge_intents (
            id                TEXT PRIMARY KEY,
            work_item_id      TEXT NOT NULL,
            pr_url            TEXT NOT NULL,
            status            TEXT NOT NULL,
            approved_head_sha TEXT,
            decided_head_sha  TEXT,
            reason            TEXT,
            detail            TEXT,
            automatic_merges  INTEGER NOT NULL DEFAULT 0,
            fix_owed_since    TEXT,
            on_card           INTEGER NOT NULL DEFAULT 1,
            created_at        TEXT NOT NULL,
            ended_at          TEXT
         );
         CREATE UNIQUE INDEX IF NOT EXISTS merge_intents_active_idx
            ON merge_intents(work_item_id) WHERE status = '{MERGE_INTENT_ACTIVE}';
         CREATE UNIQUE INDEX IF NOT EXISTS merge_intents_on_card_idx
            ON merge_intents(work_item_id) WHERE on_card = 1;
         CREATE INDEX IF NOT EXISTS merge_intents_by_item
            ON merge_intents(work_item_id, created_at);
         DROP VIEW IF EXISTS card_merge_intents;
         CREATE VIEW card_merge_intents AS
            SELECT work_item_id, {INTENT_JSON} AS view_json FROM merge_intents WHERE on_card = 1;
         DROP TRIGGER IF EXISTS merge_intents_follow_task;
         DROP TRIGGER IF EXISTS merge_intents_end_on_revision;
         DROP TRIGGER IF EXISTS merge_intents_clear_ended_on_revision;
         DROP TRIGGER IF EXISTS merge_intents_clear_ended_on_head_move;
         {FOLLOW_TASK_TRIGGER}
         {REVISION_TRIGGER}
         {CLEAR_ENDED_ON_REVISION}
         {CLEAR_ENDED_ON_HEAD_MOVE}",
        FOLLOW_TASK_TRIGGER = follow_task_trigger(),
        REVISION_TRIGGER = legacy_revision_trigger(),
        CLEAR_ENDED_ON_REVISION = clear_ended_on_revision_trigger(),
        CLEAR_ENDED_ON_HEAD_MOVE = clear_ended_on_head_move_trigger(),
    ))?;
    install_journal_triggers(conn)
}

/// Frozen body of shipped migration 20261118_2035; do not edit.
/// Replaced by `migrate_dequeue_tracking`.
fn legacy_revision_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_end_on_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
          AND NEW.created_via NOT LIKE '{CREATED_VIA_CI_FIX_PREFIX}%'
          AND NEW.created_via NOT LIKE '{CREATED_VIA_MERGE_CONFLICT_PREFIX}%'
         BEGIN
            UPDATE merge_intents SET
                status = '{MERGE_INTENT_INVALIDATED}',
                reason = '{MERGE_INTENT_REASON_NON_REMEDIATION_REVISION}',
                detail = 'Merge request ended: a revision started that is not an automatic CI or conflict fix. Review the result, then merge again.',
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}';
         END;"
    )
}

/// Frozen body of shipped migration 20261118_2035; do not edit.
/// Replaced by `migrate_dequeue_tracking`.
fn clear_ended_on_revision_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_clear_ended_on_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
         BEGIN
            UPDATE merge_intents SET on_card = 0
            WHERE work_item_id = NEW.parent_task_id AND on_card = 1
              AND status != '{MERGE_INTENT_ACTIVE}';
         END;"
    )
}

/// Upgrade existing databases without relying on same-event trigger order.
pub(crate) fn migrate_dequeue_tracking(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "merge_intents", "last_dequeue_at")? {
        conn.execute_batch("ALTER TABLE merge_intents ADD COLUMN last_dequeue_at INTEGER")?;
    }
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision;
         DROP TRIGGER IF EXISTS merge_intents_clear_ended_on_revision;
         {}",
        revision_trigger()
    ))?;
    Ok(())
}

pub(crate) const REARM_MIGRATION_ID: &str = "20261201_0520_merge_intent_rearm";

/// Keep an ended request's sentence on the card until the person acts on it,
/// and make every ending traceable.
///
/// The shipped triggers took an ended sentence off the card when a later
/// revision was inserted or the PR head moved. A request that ended while
/// automatic fixes were still running therefore lost its explanation before
/// the card returned to Ready, and the card gave no sign a merge had been
/// asked for. `traced_at` lets the engine log an ending a trigger made.
pub(crate) fn migrate_rearm(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "merge_intents", "traced_at")? {
        conn.execute_batch("ALTER TABLE merge_intents ADD COLUMN traced_at TEXT")?;
    }
    // Requests that ended before this migration are history, not news. The
    // stamp is not a board input, so it is written without journaling a
    // board change for every past request.
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS board_changes_merge_intents_UPDATE;
         UPDATE merge_intents SET traced_at = COALESCE(ended_at, created_at)
          WHERE traced_at IS NULL AND status != '{MERGE_INTENT_ACTIVE}';
         CREATE INDEX IF NOT EXISTS merge_intents_untraced_idx
            ON merge_intents(work_item_id) WHERE traced_at IS NULL AND status != '{MERGE_INTENT_ACTIVE}';
         DROP TRIGGER IF EXISTS merge_intents_end_on_revision;
         DROP TRIGGER IF EXISTS merge_intents_clear_ended_on_head_move;
         {}",
        lasting_revision_trigger()
    ))?;
    install_journal_triggers(conn)
}

/// Preserve the causing revision's name on new endings without changing the
/// shipped trigger body. Existing endings remain readable through projection.
pub(crate) fn migrate_revision_cause(conn: &Connection) -> Result<()> {
    let trigger = lasting_revision_trigger().replace(
        " Review the result, then merge again.'",
        " The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'",
    );
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision; {trigger}"
    ))?;
    Ok(())
}

pub(crate) const REVIEW_FIX_HOLD_MIGRATION_ID: &str = "20261210_0545_merge_intent_review_fix_hold";

/// Allow a human's active standing merge request that has been explicitly held
/// (`reason = 'waiting_for_review_fix'`) under the kill-switch flag to survive
/// automatic pre-merge PR review-finding revision insertion, while keeping
/// every other revision (including flag-off review revisions, scope-accepted
/// revisions, post-merge follow-ups, and human-requested revisions) ending the
/// request immediately.
pub(crate) fn migrate_review_fix_hold(conn: &Connection) -> Result<()> {
    let original = lasting_revision_trigger();
    let cause_needle = " Review the result, then merge again.'";
    let hold_needle = format!("WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}';");
    anyhow::ensure!(
        original.matches(cause_needle).count() == 2,
        "revision cause SQL changed"
    );
    anyhow::ensure!(original.matches(&hold_needle).count() == 1, "revision hold SQL changed");
    let trigger = original
        .replace(
            " Review the result, then merge again.'",
            " The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'",
        )
        .replace(
            &format!("WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}';"),
            &format!(
                "WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}'
                  AND NOT (
                      NEW.created_via LIKE '{CREATED_VIA_PR_REVIEW_PREFIX}%'
                      AND NEW.created_via NOT LIKE 'pr_review:scope%'
                      AND NEW.created_via NOT LIKE '{post_merge}%'
                      AND COALESCE(reason, '') = '{MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX}'
                  );",
                post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
            ),
        );
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision; {trigger}"
    ))?;
    Ok(())
}

pub(crate) const CLEAR_DEQUEUE_ON_END_MIGRATION_ID: &str = "20261213_0345_merge_intent_clear_dequeue_on_end";

/// Metadata key mirroring `merge_intent_end_reconciliation` for SQL readers
/// (including the end trigger, which cannot call the flag store).
pub(crate) const END_RECONCILIATION_METADATA_KEY: &str = "merge_intent_end_reconciliation";

/// SQL boolean for the `merge_intent_end_reconciliation` kill switch. Missing
/// metadata keeps it enabled (the default-on flag's behavior).
pub(crate) const END_RECONCILIATION_ENABLED_SQL: &str =
    "COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'merge_intent_end_reconciliation'), 1)";

/// Whether end-of-intent conflict reconciliation is enabled in this
/// transaction. Reads the same metadata projection as
/// [`END_RECONCILIATION_ENABLED_SQL`], which the trigger uses.
pub(crate) fn end_reconciliation_enabled(conn: &Connection) -> Result<bool> {
    Ok(
        conn.query_row(&format!("SELECT {END_RECONCILIATION_ENABLED_SQL}"), [], |row| {
            row.get(0)
        })?,
    )
}

/// Retire a task's stored GitHub queue departure whenever its active standing
/// merge request transitions to any terminal state (including trigger-driven
/// `invalidated`, `withdrawn`, and `closed` transitions), while keeping the
/// intent's `last_dequeue_at` replay watermark intact. Also clears rows that
/// already ended before this trigger existed.
pub(crate) fn migrate_clear_dequeue_on_end(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "merge_intents")?
        || !table_exists(conn, "tasks")?
        || !crate::schema_init::table_has_column(conn, "tasks", "github_dequeue_reason")?
    {
        return Ok(());
    }
    let clear_head_sql = if crate::schema_init::table_has_column(conn, "tasks", "github_dequeue_head_sha")? {
        ", github_dequeue_head_sha = NULL"
    } else {
        ""
    };
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_clear_dequeue_on_end;
         CREATE TRIGGER merge_intents_clear_dequeue_on_end
         AFTER UPDATE OF status ON merge_intents
         WHEN OLD.status = '{MERGE_INTENT_ACTIVE}' AND NEW.status != '{MERGE_INTENT_ACTIVE}'
         BEGIN
             UPDATE tasks
             SET github_dequeue_reason = NULL,
                 github_dequeue_pr_url = NULL,
                 github_dequeue_at = NULL{clear_head_sql}
             WHERE id = NEW.work_item_id
               AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = NEW.pr_url);
         END;
         UPDATE tasks
         SET github_dequeue_reason = NULL,
             github_dequeue_pr_url = NULL,
             github_dequeue_at = NULL{clear_head_sql}
         WHERE github_dequeue_reason = 'merge_conflict'
           AND NOT EXISTS (
               SELECT 1 FROM merge_intents mi
               WHERE mi.work_item_id = tasks.id
                 AND mi.status = '{MERGE_INTENT_ACTIVE}'
                 AND (tasks.github_dequeue_pr_url IS NULL OR mi.pr_url = tasks.github_dequeue_pr_url)
           )
           AND EXISTS (
               SELECT 1 FROM merge_intents mi
               WHERE mi.work_item_id = tasks.id
                 AND mi.status != '{MERGE_INTENT_ACTIVE}'
                 AND (tasks.github_dequeue_pr_url IS NULL OR mi.pr_url = tasks.github_dequeue_pr_url)
                 AND (tasks.github_dequeue_at IS NULL
                      OR (mi.ended_at IS NOT NULL AND CAST(mi.ended_at AS INTEGER) >= tasks.github_dequeue_at))
           );"
    ))?;
    Ok(())
}

pub(crate) const DELTA_REVIEW_HOLD_MIGRATION_ID: &str = "20261213_2100_merge_intent_delta_review_hold";

/// Allow an active standing merge request held in `reason = 'awaiting_delta_review'`
/// (automatic AI review on a post-merge-request repair delta) to survive
/// automatic pre-merge PR review-finding revision insertion alongside
/// `waiting_for_review_fix`.
pub(crate) fn migrate_delta_review_hold(conn: &Connection) -> Result<()> {
    let original = crate::auto_merge_migration::revision_hold_trigger();
    let hold = format!("COALESCE(reason, '') = '{MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX}'");
    anyhow::ensure!(original.matches(&hold).count() == 1, "revision hold SQL changed");
    let trigger = original.replace(
        &hold,
        &format!(
            "COALESCE(reason, '') IN ('{MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX}', '{MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW}')"
        ),
    );
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision; {trigger}"
    ))?;
    Ok(())
}

pub(crate) const CLEAR_CONFLICT_DEQUEUE_ON_END_MIGRATION_ID: &str =
    "20261214_1200_merge_intent_clear_conflict_dequeue_on_end";

/// Replacement for the original `merge_intents_clear_dequeue_on_end` trigger.
/// The first version nulled every queue-departure reason on the task, which
/// also erased a still-valid `failed_checks` rejection and its badge whenever
/// an intent ended without a new head. Only a `merge_conflict` departure is
/// stale conflict state owned by this reconciliation, so the trigger now
/// clears exactly that reason. It is also gated on the
/// `merge_intent_end_reconciliation` kill switch (mirrored into `metadata`,
/// which a trigger can read) so turning the flag off restores the previous
/// leave-the-columns-alone behaviour.
pub(crate) fn migrate_clear_conflict_dequeue_on_end(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "merge_intents")?
        || !table_exists(conn, "tasks")?
        || !crate::schema_init::table_has_column(conn, "tasks", "github_dequeue_reason")?
    {
        return Ok(());
    }
    let clear_head_sql = if crate::schema_init::table_has_column(conn, "tasks", "github_dequeue_head_sha")? {
        ", github_dequeue_head_sha = NULL"
    } else {
        ""
    };
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_clear_dequeue_on_end;
         CREATE TRIGGER merge_intents_clear_dequeue_on_end
         AFTER UPDATE OF status ON merge_intents
         WHEN OLD.status = '{MERGE_INTENT_ACTIVE}' AND NEW.status != '{MERGE_INTENT_ACTIVE}'
         BEGIN
             UPDATE tasks
             SET github_dequeue_reason = NULL,
                 github_dequeue_pr_url = NULL,
                 github_dequeue_at = NULL{clear_head_sql}
             WHERE id = NEW.work_item_id
               AND github_dequeue_reason = 'merge_conflict'
               AND {END_RECONCILIATION_ENABLED_SQL}
               AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = NEW.pr_url);
         END;"
    ))?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime flag at boot and whenever its override changes.
    pub fn set_merge_intent_end_reconciliation(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![END_RECONCILIATION_METADATA_KEY, if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }
}

/// Whether `created_via` names an automatic pre-merge PR review-finding
/// revision (excluding scope-gate decisions/revisions and post-merge follow-ups).
pub(crate) fn is_automatic_pr_review_revision_source(created_via: &str) -> bool {
    let source = created_via.trim();
    source.starts_with(CREATED_VIA_PR_REVIEW_PREFIX)
        && !source.starts_with("pr_review:scope")
        && !source.starts_with(boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX)
}

/// Prepare any active human merge request on `(root_id, pr_url)` before
/// inserting a review-finding revision in the same transaction.
///
/// - When `hold_enabled` is `true` and the revision is an automatic pre-merge
///   review-finding revision: holds the active human intent with
///   `reason = 'waiting_for_review_fix'` so the trigger keeps it active, and
///   marks any live `github_merge_intents` submission `disarm_pending` so
///   GitHub auto-merge cannot merge the revision's push before CI, re-review,
///   and significance review pass.
/// - When `hold_enabled` is `false` (default / kill switch off): clears any
///   prior `waiting_for_review_fix` hold reason so the trigger immediately
///   ends the request with today's behaviour.
///
/// - When `post_cap_release_max_cycles` is `Some(max_cycles)` and post-cap
///   findings churn is already exhausted on an active `waiting_for_review_fix`
///   or `awaiting_delta_review` hold, clears the hold reason and marks any
///   active `github_merge_intents` submission `disarm_pending` in this same
///   transaction so the revision insert immediately ends the request via
///   `merge_intents_end_on_revision`.
///
/// Auto-merge-intent consistency: this hold applies strictly to human-requested
/// merge intents. Once `merge_intents` carries an explicit `origin` column,
/// `origin = 'automatic'` rows must be excluded here so automatic merge
/// authorization is always revoked on revision insertion.
pub(crate) fn prepare_merge_intent_for_review_revision_in_tx(
    conn: &Connection,
    root_id: &str,
    pr_url: &str,
    created_via: &str,
    hold_enabled: bool,
    post_cap_release_max_cycles: Option<usize>,
) -> Result<bool> {
    if !is_automatic_pr_review_revision_source(created_via) {
        return Ok(false);
    }
    let Some(intent) = query_active(conn, root_id, pr_url)? else {
        return Ok(false);
    };
    let origin: String = conn.query_row("SELECT origin FROM merge_intents WHERE id = ?1", [&intent.id], |row| {
        row.get(0)
    })?;
    if origin == MERGE_INTENT_ORIGIN_AUTOMATIC {
        return Ok(false);
    }
    if let Some(max_cycles) = post_cap_release_max_cycles
        && crate::merge_request_review_policy::post_cap_hold_exhausted_in_tx(conn, root_id, pr_url, max_cycles)?
    {
        let changed = conn.execute(
            &format!(
                "UPDATE merge_intents
                 SET reason = NULL
                 WHERE id = ?1
                   AND status = '{MERGE_INTENT_ACTIVE}'
                   AND reason IN (?2, ?3)"
            ),
            params![
                intent.id,
                MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
                MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
            ],
        )?;
        if changed > 0 {
            let disarmed = conn.execute(
                "UPDATE github_merge_intents SET status = 'disarm_pending'
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
                params![root_id, pr_url],
            )?;
            if disarmed > 0 {
                conn.execute(
                    "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
                     WHERE id = ?1 AND pr_url = ?2",
                    params![root_id, pr_url],
                )?;
            }
        }
        return Ok(false);
    }
    if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW) {
        conn.execute(
            &format!(
                "UPDATE merge_intents
                 SET detail = 'Merge requested: fixing issues found by automatic AI review'
                 WHERE id = ?1 AND status = '{MERGE_INTENT_ACTIVE}' AND reason = ?2"
            ),
            params![intent.id, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW],
        )?;
        let disarmed = conn.execute(
            "UPDATE github_merge_intents SET status = 'disarm_pending'
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
            params![root_id, pr_url],
        )?;
        let held = crate::review_hold_withdrawal::hold_trunk_submission_in_tx(conn, root_id, pr_url)?;
        if disarmed > 0 || held {
            let detail = serde_json::json!({
                "source": "review_fix",
                "status_label": "Merge requested: fixing issues found by automatic AI review",
                "paused_label": "Merge requested: fixing issues found by automatic AI review",
            })
            .to_string();
            conn.execute(
                "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = ?3
                 WHERE id = ?1 AND pr_url = ?2",
                params![root_id, pr_url, detail],
            )?;
        }
        return Ok(true);
    }
    if !hold_enabled {
        if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX) {
            conn.execute(
                &format!(
                    "UPDATE merge_intents SET reason = NULL
                     WHERE id = ?1 AND status = '{MERGE_INTENT_ACTIVE}' AND reason = ?2"
                ),
                params![intent.id, MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX],
            )?;
        }
        return Ok(false);
    }
    conn.execute(
        &format!(
            "UPDATE merge_intents
             SET reason = ?2,
                 detail = 'Merge requested: waiting for automatic review fix'
             WHERE id = ?1 AND status = '{MERGE_INTENT_ACTIVE}'"
        ),
        params![intent.id, MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX],
    )?;
    let disarmed = conn.execute(
        "UPDATE github_merge_intents SET status = 'disarm_pending'
         WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
        params![root_id, pr_url],
    )?;
    let held = crate::review_hold_withdrawal::hold_trunk_submission_in_tx(conn, root_id, pr_url)?;
    if disarmed > 0 || held {
        let detail = serde_json::json!({
            "source": "review_fix",
            "status_label": "Merge requested: waiting for automatic review fix",
            "paused_label": "Merge requested: waiting for automatic review fix",
        })
        .to_string();
        conn.execute(
            "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = ?3
             WHERE id = ?1 AND pr_url = ?2",
            params![root_id, pr_url, detail],
        )?;
    }
    Ok(true)
}

/// A card that leaves review, changes PR, is parked, is asked for changes or
/// is blocked on something else no longer carries the request it was given.
/// The second statement takes any intent off a card it no longer describes.
fn follow_task_trigger() -> String {
    let left_review = "NEW.status NOT IN ('in_review', 'blocked')";
    let parked = "(NEW.parked_at IS NOT NULL AND OLD.parked_at IS NULL)";
    let changes_requested = "(NEW.review_required_state = 'changes_requested' \
         AND OLD.review_required_state IS NOT 'changes_requested')";
    let other_block = format!(
        "(NEW.status = 'blocked' AND COALESCE(NEW.blocked_reason, '') NOT IN ({REMEDIATION_BLOCKED_REASONS}) \
         AND (NEW.status IS NOT OLD.status OR NEW.blocked_reason IS NOT OLD.blocked_reason))"
    );
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_follow_task
         AFTER UPDATE OF status, blocked_reason, deleted_at, pr_url, parked_at, review_required_state ON tasks
         WHEN EXISTS (SELECT 1 FROM merge_intents WHERE work_item_id = NEW.id AND on_card = 1)
         BEGIN
            UPDATE merge_intents SET
                status = CASE
                    WHEN NEW.deleted_at IS NOT NULL THEN '{MERGE_INTENT_CLOSED}'
                    WHEN NEW.pr_url IS NOT OLD.pr_url THEN '{MERGE_INTENT_WITHDRAWN}'
                    WHEN NEW.status IN ('done', 'archived') THEN '{MERGE_INTENT_CLOSED}'
                    WHEN {left_review} THEN '{MERGE_INTENT_WITHDRAWN}'
                    ELSE '{MERGE_INTENT_INVALIDATED}' END,
                reason = CASE
                    WHEN NEW.deleted_at IS NOT NULL THEN '{MERGE_INTENT_REASON_TASK_DELETED}'
                    WHEN NEW.pr_url IS NOT OLD.pr_url THEN '{MERGE_INTENT_REASON_PR_REBOUND}'
                    WHEN NEW.status IN ('done', 'archived') THEN '{MERGE_INTENT_REASON_TASK_FINISHED}'
                    WHEN {left_review} THEN '{MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW}'
                    WHEN {parked} THEN '{MERGE_INTENT_REASON_PARKED}'
                    WHEN {changes_requested} THEN '{MERGE_INTENT_REASON_CHANGES_REQUESTED}'
                    ELSE '{MERGE_INTENT_REASON_BLOCKED}' END,
                detail = CASE
                    WHEN NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR {left_review} THEN NULL
                    WHEN {parked} THEN 'Merge request ended: this item was parked. Merge again when it is ready.'
                    WHEN {changes_requested}
                        THEN 'Merge request ended: a reviewer requested changes. Merge again once they are addressed.'
                    ELSE 'Merge request ended: this item became blocked on something an automatic fix does not handle. Merge again once it is unblocked.' END,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.id AND status = '{MERGE_INTENT_ACTIVE}'
              AND (NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR {left_review}
                   OR {parked} OR {changes_requested} OR {other_block});
            UPDATE merge_intents SET on_card = 0
            WHERE work_item_id = NEW.id AND on_card = 1
              AND (NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR {left_review});
         END;"
    )
}

/// Frozen body of shipped migration 20261120_0657; do not edit.
/// Replaced by `migrate_rearm`.
fn revision_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_end_on_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
         BEGIN
            UPDATE merge_intents SET on_card = 0
            WHERE work_item_id = NEW.parent_task_id AND on_card = 1
              AND status != '{MERGE_INTENT_ACTIVE}';
            UPDATE merge_intents SET
                status = '{MERGE_INTENT_INVALIDATED}',
                reason = '{MERGE_INTENT_REASON_NON_REMEDIATION_REVISION}',
                detail = 'Merge request ended: a revision started that is not an automatic CI or conflict fix. Review the result, then merge again.',
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}'
              AND NEW.created_via NOT LIKE '{CREATED_VIA_CI_FIX_PREFIX}%'
              AND NEW.created_via NOT LIKE '{CREATED_VIA_MERGE_CONFLICT_PREFIX}%';
         END;"
    )
}

/// A revision that is neither a CI fix nor a conflict resolution changes the
/// PR for a reason the request never covered: review feedback, a comment, a
/// person asking for more. Revisions always parent to the chain root, which
/// is the row an intent is recorded against.
///
/// The automatic review asking for changes is the commonest case and the one
/// a person is least likely to have seen happen, so its sentence names it.
/// An intent that had already ended keeps its sentence on the card.
pub(crate) fn lasting_revision_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_end_on_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
          AND NEW.created_via NOT LIKE '{CREATED_VIA_CI_FIX_PREFIX}%'
          AND NEW.created_via NOT LIKE '{CREATED_VIA_MERGE_CONFLICT_PREFIX}%'
         BEGIN
            UPDATE merge_intents SET
                status = '{MERGE_INTENT_INVALIDATED}',
                reason = '{MERGE_INTENT_REASON_NON_REMEDIATION_REVISION}',
                detail = CASE WHEN NEW.created_via LIKE '{CREATED_VIA_PR_REVIEW_PREFIX}%'
                    THEN 'Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.'
                    ELSE 'Merge request ended: a revision started that is not an automatic CI or conflict fix. Review the result, then merge again.' END,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}';
         END;"
    )
}

/// Frozen body of shipped migration 20261118_2035; do not edit.
/// Dropped by `migrate_rearm`.
fn clear_ended_on_head_move_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_clear_ended_on_head_move
         AFTER UPDATE OF pr_head_sha ON tasks
         WHEN NEW.pr_head_sha IS NOT OLD.pr_head_sha
          AND NULLIF(NEW.pr_head_sha, '') IS NOT NULL
         BEGIN
            UPDATE merge_intents SET on_card = 0
            WHERE work_item_id = NEW.id AND on_card = 1
              AND status != '{MERGE_INTENT_ACTIVE}'
              AND decided_head_sha IS NOT NULL
              AND decided_head_sha IS NOT NEW.pr_head_sha;
         END;"
    )
}

/// Board assembly reads `card_merge_intents`, so every write to the table is
/// a board input change. `board_projection_schema::migrate` re-installs
/// these whenever it rebuilds the journal triggers.
pub(crate) fn install_journal_triggers(conn: &Connection) -> Result<()> {
    // The journal's own migration runs before this table exists.
    if !table_exists(conn, "merge_intents")? {
        return Ok(());
    }
    for (operation, row) in [("INSERT", "NEW"), ("UPDATE", "NEW"), ("DELETE", "OLD")] {
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS board_changes_merge_intents_{operation}
             AFTER {operation} ON merge_intents BEGIN
             INSERT INTO board_changes(item_id, source) VALUES ({row}.work_item_id, 'merge_intents');
             END;"
        ))?;
    }
    Ok(())
}

/// `Task::merge_intent` from a task row. The column is optional: a SELECT
/// that does not feed a card or a single-item read omits it and reports no
/// intent.
pub(crate) fn card_column(row: &Row<'_>) -> rusqlite::Result<Option<MergeIntent>> {
    let Ok(index) = row.as_ref().column_index("merge_intent") else {
        return Ok(None);
    };
    row.get::<_, Option<String>>(index)?
        .map(|json| parse(index, &json))
        .transpose()
}

fn parse(index: usize, json: &str) -> rusqlite::Result<MergeIntent> {
    serde_json::from_str(json)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(err)))
}

pub(crate) fn query_intent(
    conn: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> Result<Option<MergeIntent>> {
    let intent_json = with_head_bounce(retry_intent_json());
    conn.query_row(
        &format!("SELECT {intent_json} FROM merge_intents WHERE {filter}"),
        params,
        |row| parse(0, &row.get::<_, String>(0)?),
    )
    .optional()
    .map_err(Into::into)
}

/// How an active intent ends when the engine, not a write to `tasks`, ends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeIntentEnd {
    /// One of the `MERGE_INTENT_*` status constants other than `active`.
    pub status: &'static str,
    /// One of the `MERGE_INTENT_REASON_*` codes.
    pub reason: &'static str,
    /// The sentence the card shows.
    pub detail: Option<String>,
    /// The PR head compared against the approved one, when a comparison was
    /// what ended the intent.
    pub decided_head_sha: Option<String>,
}

/// Whether an ended intent still explains something on its card. Endings the
/// card itself already shows (merged, closed, withdrawn, replaced) do not.
fn stays_on_card(status: &str) -> bool {
    !matches!(
        status,
        MERGE_INTENT_MERGED | MERGE_INTENT_CLOSED | MERGE_INTENT_WITHDRAWN | MERGE_INTENT_SUPERSEDED
    )
}

/// End one intent, if it still stands. Every ending made in Rust goes
/// through here, addressed by id.
#[track_caller]
pub(crate) fn end_by_id(conn: &Connection, intent_id: &str, end: &MergeIntentEnd) -> Result<bool> {
    end_by_id_at(conn, intent_id, end, std::panic::Location::caller(), true)
}

/// End one intent without running the generic decision-chore retirement sweep.
/// Used by the owner-decision answer/dismissal path so the answered chore is
/// archived once with its answer/dismissal attribution instead of being
/// pre-archived as an engine retirement.
#[track_caller]
pub(crate) fn end_by_id_without_decision_retirement(
    conn: &Connection,
    intent_id: &str,
    end: &MergeIntentEnd,
) -> Result<bool> {
    end_by_id_at(conn, intent_id, end, std::panic::Location::caller(), false)
}

fn end_by_id_at(
    conn: &Connection,
    intent_id: &str,
    end: &MergeIntentEnd,
    caller: &std::panic::Location<'_>,
    retire_decisions: bool,
) -> Result<bool> {
    let identity: Option<(String, String)> = conn
        .query_row(
            "SELECT work_item_id, pr_url FROM merge_intents WHERE id = ?1 AND status = ?2",
            params![intent_id, MERGE_INTENT_ACTIVE],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let basis = format!("merge_intent::end_by_id caller={caller}");
    let ended = crate::task_status_audit::execute(
        conn,
        &basis,
        "engine",
        &format!(
            "UPDATE merge_intents
             SET status = ?2, reason = ?3, detail = ?4, decided_head_sha = COALESCE(?5, decided_head_sha),
                 on_card = ?6, ended_at = ?7, fix_owed_since = NULL
             WHERE id = ?1 AND status = '{MERGE_INTENT_ACTIVE}'"
        ),
        params![
            intent_id,
            end.status,
            end.reason,
            end.detail,
            end.decided_head_sha,
            stays_on_card(end.status),
            now_string()
        ],
    )? > 0;
    if ended && let Some((work_item_id, pr_url)) = identity {
        crate::merge_blocking::clear_github_queue_departure(conn, &work_item_id, &pr_url)?;
        crate::merge_conflict_merging::forget_confirmed_for_intent(conn, intent_id)?;
        if retire_decisions {
            let _ = crate::merge_intent_decision::retire_decisions_for_item_in_tx(
                conn,
                None,
                &work_item_id,
                None,
                "standing merge request ended",
            )?;
        }
    }
    Ok(ended)
}

pub(crate) fn query_active(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<Option<MergeIntent>> {
    query_intent(
        conn,
        &format!("work_item_id = ?1 AND pr_url = ?2 AND status = '{MERGE_INTENT_ACTIVE}'"),
        params![work_item_id, pr_url],
    )
}

/// Stage [`boss_event_bus::Event::MergeIntentWaitSatisfied`] onto `pending`
/// when `work_item_id` (or its revision chain root) currently has an active
/// merge intent bound to its PR. No-op when no active merge intent exists, so
/// ordinary PR reviews never trigger extra merge-flow work or GitHub probes.
pub(crate) fn stage_wait_satisfied_if_active_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
    reason: &str,
    head_sha: Option<&str>,
) -> Result<bool> {
    if !crate::schema_init::table_exists(conn, "merge_intents")? {
        return Ok(false);
    }
    let root_id = crate::chain_helpers::chain_root(conn, work_item_id)?;
    let requested_head = head_sha.map(str::trim).filter(|sha| !sha.is_empty());
    let active: Option<(String, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT mi.pr_url, COALESCE(?2, NULLIF(TRIM(t.pr_head_sha), ''))
                 FROM merge_intents mi
                 JOIN tasks t ON t.id = mi.work_item_id
                 WHERE mi.work_item_id = ?1
                   AND mi.status = '{MERGE_INTENT_ACTIVE}'
                   AND t.deleted_at IS NULL
                   AND t.pr_url = mi.pr_url
                 LIMIT 1"
            ),
            params![root_id, requested_head],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((pr_url, resolved_head)) = active else {
        return Ok(false);
    };
    if pr_url.is_empty() {
        return Ok(false);
    }
    pending.push(boss_event_bus::Event::MergeIntentWaitSatisfied {
        work_item_id: root_id,
        pr_url,
        reason: reason.to_owned(),
        head_sha: resolved_head,
    });
    Ok(true)
}

/// Stage [`boss_event_bus::Event::MergeIntentWaitSatisfied`] when a pre-merge
/// review-findings revision is archived, deleted, or otherwise closed. Those
/// closes make [`WorkDb::merge_intent_delta_findings_wait`] return
/// `AllNonBlocking`; without a wake the standing merge request stays parked.
pub(crate) fn stage_findings_revision_dropped_if_active_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    task_id: &str,
) -> Result<bool> {
    let Some(task) = query_task(conn, task_id)? else {
        return Ok(false);
    };
    if task.kind != TaskKind::Revision || !is_automatic_pr_review_revision_source(&task.created_via) {
        return Ok(false);
    }
    stage_wait_satisfied_if_active_in_tx(
        conn,
        pending,
        task.parent_task_id.as_deref().unwrap_or(task_id),
        "review_findings_revision_dropped",
        None,
    )
}

/// An ended request already absorbed this merge-conflict dequeue, or ended at
/// or after the event. Timeline replay must not rewrite the task columns the
/// end trigger or backfill cleared. A later event still records.
fn ended_intent_already_handled_conflict_dequeue(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    event_created_at: i64,
) -> Result<bool> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS (
                 SELECT 1 FROM merge_intents
                 WHERE work_item_id = ?1 AND pr_url = ?2
                   AND status != '{MERGE_INTENT_ACTIVE}'
                   AND (
                       last_dequeue_at >= ?3
                       OR (ended_at IS NOT NULL AND CAST(ended_at AS INTEGER) >= ?3)
                   )
             )"
        ),
        params![work_item_id, pr_url, event_created_at],
        |row| row.get(0),
    )?)
}

/// The merge poller observed `pr_url` merge or close. Runs before the card
/// moves to `done`, so the intent records which of the two happened rather
/// than the trigger's generic `task_finished`. Scoped to the PR observed: a
/// late probe of a PR the item is no longer bound to ends nothing.
pub(crate) fn end_on_pr_terminal(conn: &Connection, work_item_id: &str, pr_url: &str, merged: bool) -> Result<bool> {
    let Some(intent) = query_active(conn, work_item_id, pr_url)? else {
        return Ok(false);
    };
    let end = MergeIntentEnd {
        status: if merged {
            MERGE_INTENT_MERGED
        } else {
            MERGE_INTENT_CLOSED
        },
        reason: if merged {
            MERGE_INTENT_REASON_MERGED
        } else {
            MERGE_INTENT_REASON_TASK_FINISHED
        },
        detail: None,
        decided_head_sha: None,
    };
    end_by_id(conn, &intent.id, &end)
}

/// What the engine knows about fixes made since a merge was requested.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeIntentRemediation {
    /// The merge attempt left the queue on failed checks and no CI fix has
    /// been started for it yet. One is owed; nothing can be concluded until
    /// it exists. An existing merge-queue attempt for the same head, even
    /// one created before this dequeue, counts as handling the obligation.
    pub fix_owed: bool,
    /// Seconds since `fix_owed_since` when [`Self::fix_owed`] is true.
    pub fix_owed_age_secs: Option<i64>,
    /// CI-fix attempts started since the request.
    pub ci_fixes: usize,
    /// Conflict resolutions started since the request.
    pub conflict_resolutions: usize,
    /// Automatic pre-merge PR review-finding revisions created since the request.
    pub review_fix_revisions: usize,
    /// Base-freshness updates that rewrote the approved head. One may have
    /// started before this request was made.
    pub base_updates: usize,
}

/// Why a failed-checks dequeue will not mint a CI-fix attempt. The standing
/// merge request ends instead of waiting for a row that never arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeIntentCiFixDecline {
    /// The product (or PR label) has automatic PR maintenance turned off.
    MaintenanceDisabled,
    /// The CI-fix budget is zero or already spent.
    BudgetExhausted,
    /// A `ci_remediations` row already exists for this merge-queue episode.
    EpisodeAlreadyHandled,
    /// A person suppressed CI remediation for this head.
    Suppressed,
}

impl MergeIntentCiFixDecline {
    fn detail(self) -> &'static str {
        match self {
            Self::MaintenanceDisabled => {
                "Review before merging again: automatic PR maintenance is off, so the merge that failed checks will not be retried."
            }
            Self::BudgetExhausted => boss_protocol::MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED,
            Self::EpisodeAlreadyHandled => {
                "Review before merging again: this PR head already had a CI fix after a merge-queue failure. Merge again to retry."
            }
            Self::Suppressed => {
                "Review before merging again: automatic CI fixes are suppressed for this PR head. Merge again when you want them retried."
            }
        }
    }

    fn end(self, decided_head_sha: Option<String>) -> MergeIntentEnd {
        let reason = match self {
            Self::BudgetExhausted => boss_protocol::MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED,
            _ => MERGE_INTENT_REASON_CI_FIX_DECLINED,
        };
        MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason,
            detail: Some(self.detail().to_owned()),
            decided_head_sha,
        }
    }
}

/// `RemovedFromMergeQueueEvent.reason` values whose cause the engine fixes
/// itself, so the person's standing merge request survives the departure.
/// Every other reason ends the request.
pub const MERGE_QUEUE_ENGINE_FIXABLE_REASONS: &[&str] = &["failed_checks", "merge_conflict"];

/// Whether a merge-queue dequeue reason leaves the standing request in
/// place. GitHub's `reason` is a free-form string, so anything outside
/// [`MERGE_QUEUE_ENGINE_FIXABLE_REASONS`] is a genuine removal.
pub fn merge_queue_reason_keeps_request(reason: &str) -> bool {
    MERGE_QUEUE_ENGINE_FIXABLE_REASONS
        .iter()
        .any(|engine_fixable| reason.eq_ignore_ascii_case(engine_fixable))
}

/// What a merge-queue departure meant for the standing request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeQueueDeparture {
    /// No request stands for this PR.
    NoIntent,
    /// The request stands and the engine is expected to fix the cause.
    Standing,
    /// Nothing the engine fixes removed the PR, so the request ended.
    Ended,
}

/// What became of a merge the engine requested again for a standing request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeIntentRearm {
    /// The request still stood. The submission is recorded, the card is in
    /// Merging, and this is how many merges the engine has now requested
    /// under the request.
    Recorded { automatic_merges: i64 },
    /// A person asked again while GitHub was being called. Their request
    /// owns the merge GitHub now has.
    Superseded,
    /// The request ended while GitHub was being called, so nobody is asking
    /// for the merge GitHub accepted. Nothing was recorded; the caller must
    /// have it turned off.
    Ended,
}

/// What the automatic review concluded about the PR head the merge poller
/// last stored for an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeIntentReviewClearance {
    /// The newest review of this exact head finished with no findings.
    ReviewedClean,
    /// The review gate skipped this head because the push that produced it
    /// changed nothing to review: a pure rebase, or an empty or trivial diff.
    NothingToReview,
    /// Neither. The review found something, gave up, was skipped at the
    /// review-cycle cap, does not apply to this item, or never ran for this
    /// head. A missing judgement is not a clean one.
    NotCleared,
}

/// SQL predicate: does `table`'s row belong to the merge-queue episode of the
/// PR head named by the SQL expression `head`? The owed-fix check uses it
/// to treat an existing same-head attempt as handling the obligation.
fn episode_head_match_sql(table: &str, head: &str) -> String {
    format!(
        "({table}.head_sha_at_trigger = 'mq:' || {head} OR {table}.head_sha_at_trigger = {head} OR {table}.before_commit_sha = {head})"
    )
}

/// Whether the failed-checks fix this intent is owed is still unfulfilled,
/// and how long the obligation has stood. Owed means the intent was stamped
/// at a failed-checks dequeue and no CI attempt has been minted for it: none
/// created at or after the stamp, and none already keyed to the PR head's
/// merge-queue episode.
fn fix_owed_on(conn: &Connection, intent: &MergeIntent) -> Result<(bool, Option<i64>)> {
    let approved_match = episode_head_match_sql("cr", "mi.approved_head_sha");
    let pr_head_match = episode_head_match_sql("cr", "t.pr_head_sha");
    let (owed, age): (bool, Option<i64>) = conn.query_row(
        &format!(
            "SELECT
                mi.fix_owed_since IS NOT NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM ci_remediations cr
                    WHERE cr.work_item_id = mi.work_item_id
                      AND (
                        CAST(cr.created_at AS INTEGER) >= CAST(mi.fix_owed_since AS INTEGER)
                        OR (
                          cr.failure_kind = 'merge_queue_rebounce'
                          AND (
                            (NULLIF(mi.approved_head_sha, '') IS NOT NULL AND {approved_match})
                            OR EXISTS (
                                SELECT 1 FROM tasks t
                                 WHERE t.id = mi.work_item_id
                                   AND NULLIF(t.pr_head_sha, '') IS NOT NULL
                                   AND {pr_head_match}))))),
                CASE WHEN mi.fix_owed_since IS NOT NULL
                     THEN CAST(strftime('%s', 'now') AS INTEGER) - CAST(mi.fix_owed_since AS INTEGER)
                     ELSE NULL END
             FROM merge_intents mi WHERE mi.id = ?1"
        ),
        [&intent.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((owed, if owed { age } else { None }))
}

/// End a request that is still owed a CI fix the rebounce path declined to
/// mint. A request whose fix was already minted (this sweep or an earlier
/// one) is left alone, which is why a repeated decline on the same episode
/// is harmless.
fn end_owed_ci_fix(conn: &Connection, work_item_id: &str, pr_url: &str, why: MergeIntentCiFixDecline) -> Result<bool> {
    let Some(intent) = query_active(conn, work_item_id, pr_url)? else {
        return Ok(false);
    };
    // Ownership is by creation time: an attempt minted since the stamp is
    // this request's own fix. An older attempt on the same head is the very
    // reason the decline fired, so it must not keep the request standing.
    let own_fix_minted: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM ci_remediations cr, merge_intents mi
              WHERE mi.id = ?1 AND cr.work_item_id = mi.work_item_id
                AND CAST(cr.created_at AS INTEGER) >= CAST(mi.fix_owed_since AS INTEGER))",
        [&intent.id],
        |row| row.get(0),
    )?;
    let stamped: bool = conn.query_row(
        "SELECT fix_owed_since IS NOT NULL FROM merge_intents WHERE id = ?1",
        [&intent.id],
        |row| row.get(0),
    )?;
    if !stamped || own_fix_minted {
        return Ok(false);
    }
    let head = crate::merge_intent_continuation::queue_failure_head(conn, work_item_id, &intent)?;
    end_by_id(conn, &intent.id, &why.end(head))
}

/// Terminal Trunk intent status: the queue rejected the pull request and Boss
/// will not repair it. The durable record that hands the merge back.
pub(crate) const TRUNK_INTENT_STATUS_REPAIR_DECLINED: &str = "repair_declined";

/// Active-request reason while a Merge press on a queue-parked PR is still
/// settling the request: background settlement leaves such a request alone.
pub const MERGE_INTENT_CLAIMED_REASON: &str = "resuming_parked_request";

/// [`WorkDb::record_merge_intent`] inside the caller's transaction, for a
/// change that must stand or fall with other writes (a person's answer).
pub(crate) fn record_merge_intent_in_tx(
    tx: &Connection,
    work_item_id: &str,
    pr_url: &str,
    approved_head_sha: Option<&str>,
) -> Result<MergeIntent> {
    record_merge_intent_in_tx_keeping_decision(tx, work_item_id, pr_url, approved_head_sha, None)
}

/// Same as [`record_merge_intent_in_tx`], optionally keeping one decision chore
/// (`keep_created_via`) intact so an owner answer on that chore retains its
/// human answer attribution rather than being pre-retired as an engine action.
pub(crate) fn record_merge_intent_in_tx_keeping_decision(
    tx: &Connection,
    work_item_id: &str,
    pr_url: &str,
    approved_head_sha: Option<&str>,
    keep_created_via: Option<&str>,
) -> Result<MergeIntent> {
    record_merge_intent_with_origin_in_tx(
        tx,
        work_item_id,
        pr_url,
        approved_head_sha,
        MERGE_INTENT_ORIGIN_HUMAN,
        None,
        keep_created_via,
    )
}

pub(crate) enum AutomaticMergeIntentOutcome {
    Recorded(Box<MergeIntent>),
    HumanStands(String),
}

/// Record an automatic-origin request linked to an accepted decision.
/// A standing human or unknown request is left in place; the caller must
/// not replace it.
pub(crate) fn record_automatic_merge_intent_in_tx(
    tx: &Connection,
    work_item_id: &str,
    pr_url: &str,
    approved_head_sha: Option<&str>,
    decision_id: &str,
) -> Result<AutomaticMergeIntentOutcome> {
    let standing: Option<(String, String)> = tx
        .query_row(
            &format!(
                "SELECT id, origin FROM merge_intents
                 WHERE work_item_id = ?1 AND status = '{MERGE_INTENT_ACTIVE}'"
            ),
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((intent_id, origin)) = standing
        && origin != MERGE_INTENT_ORIGIN_AUTOMATIC
    {
        return Ok(AutomaticMergeIntentOutcome::HumanStands(intent_id));
    }
    record_merge_intent_with_origin_in_tx(
        tx,
        work_item_id,
        pr_url,
        approved_head_sha,
        MERGE_INTENT_ORIGIN_AUTOMATIC,
        Some(decision_id),
        None,
    )
    .map(|intent| AutomaticMergeIntentOutcome::Recorded(Box::new(intent)))
}

fn record_merge_intent_with_origin_in_tx(
    tx: &Connection,
    work_item_id: &str,
    pr_url: &str,
    approved_head_sha: Option<&str>,
    origin: &str,
    decision_id: Option<&str>,
    keep_created_via: Option<&str>,
) -> Result<MergeIntent> {
    let now = now_string();
    tx.execute(
        &format!(
            "UPDATE merge_intents
             SET status = '{MERGE_INTENT_SUPERSEDED}', reason = '{MERGE_INTENT_REASON_NEW_REQUEST}',
                 ended_at = ?2, fix_owed_since = NULL
             WHERE work_item_id = ?1 AND status = '{MERGE_INTENT_ACTIVE}'"
        ),
        params![work_item_id, now],
    )?;
    tx.execute(
        "UPDATE merge_intents SET on_card = 0 WHERE work_item_id = ?1 AND on_card = 1",
        [work_item_id],
    )?;
    let id = next_id("mi");
    tx.execute(
        &format!(
            "INSERT INTO merge_intents
                (id, work_item_id, pr_url, status, approved_head_sha, created_at, origin, decision_id)
             VALUES (?1, ?2, ?3, '{MERGE_INTENT_ACTIVE}',
                     COALESCE(NULLIF(?4, ''), (SELECT NULLIF(pr_head_sha, '') FROM tasks WHERE id = ?2)),
                     ?5, ?6, ?7)"
        ),
        params![id, work_item_id, pr_url, approved_head_sha, now, origin, decision_id],
    )?;
    let intent = query_intent(tx, "id = ?1", [&id])?.context("merge intent vanished after insert")?;
    crate::merge_blocking::clear_github_queue_departure(tx, work_item_id, pr_url)?;
    let _ = crate::merge_intent_decision::retire_decisions_for_item_in_tx(
        tx,
        None,
        work_item_id,
        keep_created_via,
        "superseded by newer merge request",
    )?;
    Ok(intent)
}

pub(crate) fn query_intent_by_id(conn: &Connection, id: &str) -> Result<Option<MergeIntent>> {
    query_intent(conn, "id = ?1", [id])
}

/// End the active automatic-origin request for this item and PR, if one stands.
pub(crate) fn end_automatic_origin_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    end: &MergeIntentEnd,
) -> Result<bool> {
    let intent_id: Option<String> = conn
        .query_row(
            &format!(
                "SELECT id FROM merge_intents
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = '{MERGE_INTENT_ACTIVE}'
                   AND origin = '{MERGE_INTENT_ORIGIN_AUTOMATIC}'"
            ),
            params![work_item_id, pr_url],
            |row| row.get(0),
        )
        .optional()?;
    let Some(intent_id) = intent_id else {
        return Ok(false);
    };
    end_by_id(conn, &intent_id, end)
}

/// Log that a standing merge request was kept when `revision`, an automatic
/// CI or conflict fix, was created for its item. The counterpart of the
/// ending the revision trigger makes for any other revision, which
/// [`WorkDb::trace_ended_merge_intents`] logs.
pub(crate) fn trace_kept_through_fix_revision(conn: &Connection, revision: &Task) -> Result<()> {
    let is_repair = revision.created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX)
        || revision.created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX);
    let is_review_fix = is_automatic_pr_review_revision_source(&revision.created_via);
    let Some(parent) = revision
        .parent_task_id
        .as_deref()
        .filter(|_| is_repair || is_review_fix)
    else {
        return Ok(());
    };
    let Some(intent) = query_intent(
        conn,
        &format!("work_item_id = ?1 AND status = '{MERGE_INTENT_ACTIVE}'"),
        [parent],
    )?
    else {
        return Ok(());
    };
    let reason = if is_review_fix {
        "automatic_review_fix_revision"
    } else {
        "automatic_fix_revision"
    };
    tracing::info!(
        work_item_id = %intent.work_item_id,
        pr_url = %intent.pr_url,
        intent_id = %intent.id,
        revision_task_id = %revision.id,
        created_via = %revision.created_via,
        reason,
        "merge intent: request kept; an automatic fix revision started for it",
    );
    Ok(())
}

struct MergeRequestWrite<'a> {
    waiting: bool,
    rearmed_intent: Option<&'a str>,
    confirmation: Option<&'a str>,
    retry: Option<(i64, i64, &'a str)>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record that a person asked for this item's PR to be merged. A request
    /// already standing for the item is superseded: asking again is a fresh
    /// approval of the PR as it is now. `approved_head_sha` falls back to the
    /// head the merge poller last stored for the item.
    pub fn record_merge_intent(
        &self,
        work_item_id: &str,
        pr_url: &str,
        approved_head_sha: Option<&str>,
    ) -> Result<MergeIntent> {
        self.record_merge_request(
            work_item_id,
            pr_url,
            approved_head_sha,
            MergeRequestWrite {
                waiting: false,
                rearmed_intent: None,
                confirmation: None,
                retry: None,
            },
        )
        .map(|(intent, _)| intent)
    }

    /// [`Self::record_merge_intent`] for a request that a Merge press on a
    /// queue-parked PR is still settling. The claim is part of the same write
    /// that records the request, so no background pass can settle the
    /// request, or the parked submission it resumes, before the press has
    /// finished. [`Self::release_merge_intent_claim`] lifts it.
    pub fn record_claimed_merge_intent(&self, work_item_id: &str, pr_url: &str) -> Result<MergeIntent> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let recorded = record_merge_intent_in_tx(&tx, work_item_id, pr_url, None)?;
        tx.execute(
            "UPDATE merge_intents SET reason = ?2 WHERE id = ?1",
            params![recorded.id, MERGE_INTENT_CLAIMED_REASON],
        )?;
        let intent = query_intent(&tx, "id = ?1", [&recorded.id])?.context("merge intent vanished after insert")?;
        tx.commit()?;
        Ok(intent)
    }

    /// Lift the claim [`Self::record_claimed_merge_intent`] put on a request,
    /// leaving it an ordinary standing request. Returns whether a claim was lifted.
    pub fn release_merge_intent_claim(&self, intent_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.execute(
            &format!(
                "UPDATE merge_intents SET reason = NULL
                 WHERE id = ?1 AND status = '{MERGE_INTENT_ACTIVE}' AND reason = ?2"
            ),
            params![intent_id, MERGE_INTENT_CLAIMED_REASON],
        )? > 0)
    }

    /// Hold a merge locally when GitHub cannot queue it. The waiting marker
    /// and approved head commit atomically, so restart cannot lose the request.
    pub fn record_waiting_merge_intent(&self, work_item_id: &str, pr_url: &str, head_sha: &str) -> Result<MergeIntent> {
        self.record_merge_request(
            work_item_id,
            pr_url,
            Some(head_sha),
            MergeRequestWrite {
                waiting: true,
                rearmed_intent: None,
                confirmation: None,
                retry: None,
            },
        )
        .map(|(intent, _)| intent)
    }

    /// Transfer the precise submission a disarm raced with to a local wait.
    /// A later replacement must never be retired by the older re-arm result.
    pub fn record_waiting_merge_rearm(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
        github_intent_id: &str,
    ) -> Result<MergeIntent> {
        self.record_merge_request(
            work_item_id,
            pr_url,
            Some(head_sha),
            MergeRequestWrite {
                waiting: true,
                rearmed_intent: Some(github_intent_id),
                confirmation: None,
                retry: None,
            },
        )
        .map(|(intent, _)| intent)
    }

    /// Keep the owner's confirmed revisions atomically with a locally waiting request.
    pub fn record_confirmed_waiting_merge_intent(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
        confirmation: &str,
    ) -> Result<MergeIntent> {
        self.record_merge_request(
            work_item_id,
            pr_url,
            Some(head_sha),
            MergeRequestWrite {
                waiting: true,
                rearmed_intent: None,
                confirmation: Some(confirmation),
                retry: None,
            },
        )
        .map(|(intent, _)| intent)
    }

    /// Record the waiting request and its GitHub retry in one transaction.
    /// Returns false when the retry budget is exhausted.
    pub fn record_confirmed_waiting_merge_retry(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
        confirmation: &str,
        retry: (i64, i64, &str),
    ) -> Result<bool> {
        self.record_merge_request(
            work_item_id,
            pr_url,
            Some(head_sha),
            MergeRequestWrite {
                waiting: true,
                rearmed_intent: None,
                confirmation: Some(confirmation),
                retry: Some(retry),
            },
        )
        .map(|(_, kept)| kept)
    }

    fn record_merge_request(
        &self,
        work_item_id: &str,
        pr_url: &str,
        approved_head_sha: Option<&str>,
        write: MergeRequestWrite<'_>,
    ) -> Result<(MergeIntent, bool)> {
        let MergeRequestWrite {
            waiting,
            rearmed_intent,
            confirmation,
            retry,
        } = write;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if waiting {
            let current: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_url = ?2
                 AND deleted_at IS NULL AND parked_at IS NULL
                 AND (status = 'in_review' OR (status = 'blocked' AND blocked_reason IN ('ci_failure', 'ci_failure_exhausted', 'merge_conflict'))))",
                params![work_item_id, pr_url], |row| row.get(0),
            )?;
            anyhow::ensure!(
                current,
                "The work item moved on before its merge request could be saved."
            );
        }
        if let Some(intent_id) = rearmed_intent {
            let retired = tx.execute(
                "UPDATE github_merge_intents SET status = 'waiting_for_checks'
                 WHERE id = ?1 AND work_item_id = ?2 AND pr_url = ?3 AND status = 'active'",
                params![intent_id, work_item_id, pr_url],
            )?;
            anyhow::ensure!(
                retired == 1,
                "A newer merge request replaced the request being re-armed."
            );
            tx.execute(
                "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL WHERE id = ?1 AND pr_url = ?2",
                params![work_item_id, pr_url],
            )?;
        }
        let recorded = record_merge_intent_in_tx(&tx, work_item_id, pr_url, approved_head_sha)?;
        let id = recorded.id;
        if let Some(request) = confirmation {
            crate::merge_conflict_merging::link_confirmed_request_to_intent(&tx, request, &id)?;
        }
        if waiting {
            // A completed mechanical rebase may have handed this request back
            // while checks run. Its old progress text must not hide the wait.
            tx.execute(
                "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
                 WHERE id = ?1 AND pr_url = ?2 AND merge_queue_state = 'resolving_conflicts'",
                params![work_item_id, pr_url],
            )?;
            tx.execute(
                "UPDATE merge_intents SET reason = 'waiting_for_checks', detail = 'Will merge when checks pass' WHERE id = ?1",
                [&id],
            )?;
        }
        let kept = if let Some((now, not_before, reason)) = retry {
            crate::merge_retry::schedule_github_merge_retry_in_tx(&tx, &id, now, not_before, reason)?
        } else {
            true
        };
        let intent = query_intent(&tx, "id = ?1", [&id])?.context("merge intent vanished after insert")?;
        tx.commit()?;
        Ok((intent, kept))
    }

    /// The request standing for this exact item and PR.
    pub fn active_merge_intent(&self, work_item_id: &str, pr_url: &str) -> Result<Option<MergeIntent>> {
        let conn = self.connect()?;
        query_active(&conn, work_item_id, pr_url)
    }

    /// Work items with a merge attempt in flight: an active merge request,
    /// an active GitHub-native auto-merge request or an active Trunk queue
    /// episode. The merge poller probes these PRs in full on every pass,
    /// whatever else it knows about them, because their next transition is
    /// the merge itself.
    ///
    /// Each arm filters on `status = 'active'`, the predicate of the partial
    /// unique index on that table, so the cost follows the number of merges
    /// in flight, not the history of merges.
    pub fn list_work_item_ids_with_pending_merge(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT work_item_id FROM merge_intents
              WHERE status = '{MERGE_INTENT_ACTIVE}'
             UNION
             SELECT work_item_id FROM github_merge_intents
              WHERE status = 'active'
             UNION
             SELECT work_item_id FROM trunk_merge_intents
              WHERE status = 'active'"
        ))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(collect_rows(rows)?.into_iter().collect())
    }

    /// Active standing merge intents joined with their non-deleted work item
    /// (`PendingMergeCheck`), for the merge-flow event subscriber's startup
    /// and crash-recovery reconcile pass.
    pub fn list_active_merge_intent_candidates(&self) -> Result<Vec<PendingMergeCheck>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT mi.work_item_id, t.product_id, mi.pr_url
               FROM merge_intents mi
               JOIN tasks t ON t.id = mi.work_item_id AND t.deleted_at IS NULL
              WHERE mi.status = '{MERGE_INTENT_ACTIVE}'
                AND t.pr_url = mi.pr_url AND {}
              ORDER BY CAST(mi.created_at AS INTEGER) ASC, mi.rowid ASC",
            crate::parking::upkeep_eligible_task_sql("t"),
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok(PendingMergeCheck {
                work_item_id: row.get(0)?,
                product_id: row.get(1)?,
                pr_url: row.get(2)?,
            })
        })?;
        collect_rows(rows)
    }

    /// The PR's merge attempt left GitHub's merge queue for `queue_reason`.
    /// Failed checks and a merge conflict are what the engine fixes, so the
    /// request stands through them unless a CI fix will not be minted (see
    /// [`MergeIntentCiFixDecline`]). Anything else (someone removed it, the
    /// queue was cleared, a reason this engine does not know) is not the
    /// engine's to undo and ends the request rather than leave it standing
    /// for a later fix to act on.
    ///
    /// The timeline event owns the failed head, even when a newer PR head
    /// has already been observed. Never attribute a replay to that newer head.
    pub fn note_merge_intent_left_queue_at_head(
        &self,
        work_item_id: &str,
        pr_url: &str,
        queue_reason: &str,
        event_created_at: i64,
        head_sha: Option<&str>,
    ) -> Result<MergeQueueDeparture> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reason = queue_reason.to_ascii_lowercase();
        let Some(intent) = query_active(&tx, work_item_id, pr_url)? else {
            // The active-intent path consults `last_dequeue_at` before
            // persisting. With no standing request, a merge-conflict replay
            // of an event the ended request already handled (or that predates
            // `ended_at`, covering backfill without a watermark) must not
            // restore `github_dequeue_*`. Other reasons, including
            // `failed_checks`, still persist. With the end-reconciliation
            // kill switch off, the trigger no longer clears the columns, so
            // replay suppression is disabled too and the previous behaviour
            // is restored.
            let reconciliation_enabled = end_reconciliation_enabled(&tx)?;
            let persist = reason != "merge_conflict"
                || !reconciliation_enabled
                || !ended_intent_already_handled_conflict_dequeue(&tx, work_item_id, pr_url, event_created_at)?;
            if persist {
                crate::merge_blocking::persist_github_queue_departure(
                    &tx,
                    work_item_id,
                    pr_url,
                    &reason,
                    event_created_at,
                    head_sha,
                )?;
            }
            tx.commit()?;
            return Ok(MergeQueueDeparture::NoIntent);
        };
        // Timeline replay must not revive an old obligation or withdraw a newer request.
        // This ordering assumes the host's UTC clock is synchronized with GitHub:
        // requests and remediations use local time, but dequeues use GitHub time.
        // Clock skew can reject a fresh dequeue or misattribute a fix.
        let observed = tx.execute(
            "UPDATE merge_intents SET last_dequeue_at = ?2, last_dequeue_reason = ?3 WHERE id = ?1
             AND CAST(created_at AS INTEGER) < ?2
             AND (last_dequeue_at IS NULL OR last_dequeue_at < ?2)",
            params![intent.id, event_created_at, reason],
        )?;
        if observed == 0 {
            return Ok(MergeQueueDeparture::Standing);
        }
        crate::merge_blocking::persist_github_queue_departure(
            &tx,
            work_item_id,
            pr_url,
            &reason,
            event_created_at,
            head_sha,
        )?;
        let departure = if reason.eq_ignore_ascii_case("failed_checks") {
            // The rebounce producer decides whether a fix is minted, through
            // the real maintenance, budget, suppression and episode gates, and
            // ends the request when it declines. Here the engine only records
            // that a fix is owed.
            tx.execute(
                "UPDATE merge_intents SET fix_owed_since = ?2 WHERE id = ?1",
                params![intent.id, event_created_at.to_string()],
            )?;
            MergeQueueDeparture::Standing
        } else if merge_queue_reason_keeps_request(&reason) {
            // A conflict is the engine's to resolve. Recorded with the
            // dequeue itself so a restart between the two cannot lose it.
            if reason == "merge_conflict" {
                crate::merge_conflict_handoff::owe_fix(
                    &tx,
                    &intent,
                    crate::merge_conflict_handoff::ConflictSource::MergeQueueRejection,
                    head_sha,
                    event_created_at,
                )?;
            }
            MergeQueueDeparture::Standing
        } else {
            let end = MergeIntentEnd {
                status: MERGE_INTENT_LAPSED,
                reason: MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
                detail: Some(format!(
                    "Merge again when ready: the PR was removed from the merge queue ({queue_reason})."
                )),
                decided_head_sha: None,
            };
            end_by_id(&tx, &intent.id, &end)?;
            MergeQueueDeparture::Ended
        };
        let mut pending = PendingEvents::new();
        pending.push(boss_event_bus::Event::MergeIntentLeftQueue {
            work_item_id: work_item_id.to_owned(),
            pr_url: pr_url.to_owned(),
            reason,
            head_sha: head_sha.map(str::to_owned),
        });
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(departure)
    }

    /// End a standing request that is waiting for a CI fix that the rebounce
    /// path has declined to mint. No-ops unless `fix_owed_since` is set, so
    /// a conflict-only request or a request whose fix already started is
    /// left alone.
    pub fn decline_owed_merge_intent_ci_fix(
        &self,
        work_item_id: &str,
        pr_url: &str,
        why: MergeIntentCiFixDecline,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let ended = end_owed_ci_fix(&conn, work_item_id, pr_url, why)?;
        drop(conn);
        self.retire_declined_trunk_intent(work_item_id, pr_url, why)?;
        Ok(ended)
    }

    /// Retire a rejected Trunk intent whose repair will never be minted:
    /// left active and `failed`, it reads as Boss still repairing. The queue
    /// columns are left for the Trunk poller, which clears them and publishes
    /// the change. No-ops when the kill switch is off.
    fn retire_declined_trunk_intent(
        &self,
        work_item_id: &str,
        pr_url: &str,
        why: MergeIntentCiFixDecline,
    ) -> Result<()> {
        // An episode already handled has its own attempt, live or stopped.
        if matches!(why, MergeIntentCiFixDecline::EpisodeAlreadyHandled) || !self.merge_conflict_engine_owned()? {
            return Ok(());
        }
        let Some(intent) = self.get_active_trunk_merge_intent(work_item_id)? else {
            return Ok(());
        };
        if intent.pr_url == pr_url && matches!(intent.last_trunk_state.as_deref(), Some("failed" | "pending_failure")) {
            self.retire_trunk_merge_intent(&intent.id, TRUNK_INTENT_STATUS_REPAIR_DECLINED)?;
        }
        Ok(())
    }

    /// Record that GitHub accepted a merge of `head_sha` the engine requested
    /// again for the request `intent_id`, and put the card in Merging. The
    /// request stays active: it is the same request, on its next attempt.
    ///
    /// Atomic with the check that the request still stands, so a request
    /// that ended while GitHub was being called is never given a submission
    /// (see [`MergeIntentRearm`]). `approved_head_sha` keeps the head the
    /// person approved; `decided_head_sha` records the head merged instead.
    pub fn record_merge_intent_rearm(&self, intent_id: &str, head_sha: &str) -> Result<MergeIntentRearm> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(intent) = query_intent(&tx, "id = ?1", [intent_id])? else {
            return Ok(MergeIntentRearm::Ended);
        };
        if !intent.is_active() {
            let replaced = query_active(&tx, &intent.work_item_id, &intent.pr_url)?.is_some();
            return Ok(if replaced {
                MergeIntentRearm::Superseded
            } else {
                MergeIntentRearm::Ended
            });
        }
        let confirmation: Option<String> = tx
            .query_row(
                "SELECT COALESCE(
                    (SELECT json_extract(merge_queue_detail, '$.confirmation_request_id')
                     FROM tasks WHERE id = ?1 AND pr_url = ?2
                       AND merge_queue_state = 'resolving_conflicts' AND json_valid(merge_queue_detail)),
                    (SELECT request_id FROM merge_confirmed_revisions
                     WHERE intent_id = ?3 AND work_item_id = ?1 AND pr_url = ?2 LIMIT 1)
                 )",
                params![intent.work_item_id, intent.pr_url, intent.id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        crate::github_merge_intents::record_github_merge_intent_in_tx(
            &tx,
            &GithubMergeIntentInsertInput::builder()
                .work_item_id(&intent.work_item_id)
                .pr_url(&intent.pr_url)
                .head_sha(head_sha)
                .maybe_confirmation_request_id(confirmation)
                .build(),
            &boss_engine_storage_values::merge_queue_section::queued_no_position_detail(),
        )?;
        let automatic_merges = if intent
            .decided_head_sha
            .as_deref()
            .or(intent.approved_head_sha.as_deref())
            == Some(head_sha)
        {
            intent.automatic_merges + 1
        } else {
            1
        };
        tx.execute(
            "UPDATE merge_intents
             SET automatic_merges = ?3,
                 decided_head_sha = ?2,
                 reason = CASE WHEN reason = ?4 THEN NULL ELSE reason END
             WHERE id = ?1",
            params![
                intent_id,
                head_sha,
                automatic_merges,
                crate::merge_intent_decision::OWNER_APPROVED_REMERGE_REASON,
            ],
        )?;
        tx.commit()?;
        Ok(MergeIntentRearm::Recorded { automatic_merges })
    }

    /// What the automatic review concluded about the PR head last stored for
    /// `work_item_id`, read from the same verdict the card's review badge is
    /// built from.
    ///
    /// `chain` is the heads the engine's own fixes took the PR through, from
    /// the approved head to the current one ([`Self::merge_intent_head_chain`]).
    /// A no-op skip of the current head counts as nothing to review only
    /// when each head back along `chain` is itself a no-op skip until it
    /// reaches the approved head or a head the review cleared. A skip that
    /// follows a head nobody judged (a review skipped at the cycle cap, say)
    /// does not launder that head's change.
    ///
    /// This chain rule is merge authorization, not an AI-reviewed-clean
    /// verdict. The card labels a bare `skipped_noop` as not verified clean
    /// by AI review even when this function returns [`MergeIntentReviewClearance::NothingToReview`]:
    /// the engine's own repair hops did not introduce authored change from
    /// the approved head, which is enough to keep merge intent, and not
    /// enough to claim a reviewer saw the head.
    pub fn merge_intent_review_clearance(
        &self,
        work_item_id: &str,
        chain: Option<&[String]>,
    ) -> Result<MergeIntentReviewClearance> {
        let conn = self.connect()?;
        let outcome = crate::review_badge::current_head_gate_outcome(&conn, work_item_id)?;
        Ok(match outcome.as_deref() {
            Some(crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN) => MergeIntentReviewClearance::ReviewedClean,
            Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN) => MergeIntentReviewClearance::NothingToReview,
            Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP) => {
                let Some(chain) = chain else {
                    return Ok(MergeIntentReviewClearance::NotCleared);
                };
                for (index, head) in chain.iter().enumerate().rev() {
                    if index == 0 {
                        // Back at the head the person approved.
                        return Ok(MergeIntentReviewClearance::NothingToReview);
                    }
                    match crate::review_badge::gate_outcome_at_head(&conn, work_item_id, head)?.as_deref() {
                        Some(crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN) if index + 1 < chain.len() => {
                            return Ok(MergeIntentReviewClearance::NothingToReview);
                        }
                        Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP) => {}
                        _ => return Ok(MergeIntentReviewClearance::NotCleared),
                    }
                }
                MergeIntentReviewClearance::NotCleared
            }
            _ => MergeIntentReviewClearance::NotCleared,
        })
    }

    /// The heads the PR went through between the one `intent` approved and
    /// `current_head`, if the engine's own fixes account for every step:
    /// `[approved, .., current]`. Each hop is a fix that recorded the head it
    /// started from and the head it produced, taken from `ci_remediations`
    /// and `conflict_resolutions`. Succeeded attempts count, as do abandoned
    /// merge-queue attempts the reaper superseded (`merge_queue_trigger_superseded`)
    /// and verified rebounce deliveries (`verified_requeue`): both recorded the
    /// head the fix pushed. `None` when a step is missing or ambiguous (a fix
    /// that failed or pushed nothing, a push the engine did not make, two
    /// fixes from the same head to different heads), so a head that moved for
    /// any other reason is never put down to a fix.
    pub fn merge_intent_head_chain(
        &self,
        intent: &MergeIntent,
        current_head: Option<&str>,
    ) -> Result<Option<Vec<String>>> {
        let conn = self.connect()?;
        Self::merge_intent_head_chain_on(
            &conn,
            &intent.work_item_id,
            &intent.requested_at,
            intent.approved_head_sha.as_deref(),
            current_head,
        )
    }

    pub(crate) fn merge_intent_head_chain_on(
        conn: &rusqlite::Connection,
        work_item_id: &str,
        requested_at: &str,
        approved_head: Option<&str>,
        current_head: Option<&str>,
    ) -> Result<Option<Vec<String>>> {
        let (Some(approved), Some(current)) = (approved_head, current_head) else {
            return Ok(None);
        };
        if approved == current {
            return Ok(Some(vec![approved.to_owned()]));
        }
        let mut hops: Vec<(String, String)> = Vec::new();
        let mut collect = |sql: &str, ci: bool| -> Result<()> {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(params![work_item_id, requested_at], |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                if let (Some(before), Some(after)) = row? {
                    let before = if ci {
                        crate::merge_queue_rebounce_pr_head(&before).to_owned()
                    } else {
                        before
                    };
                    if !before.is_empty() && !after.is_empty() && before != after {
                        hops.push((before, after));
                    }
                }
            }
            Ok(())
        };
        collect(
            "SELECT head_sha_at_trigger, head_sha_after FROM ci_remediations
             WHERE work_item_id = ?1
               AND (status = 'succeeded'
                    OR (status = 'abandoned' AND failure_reason IN (
                        'merge_queue_trigger_superseded', 'verified_requeue')))
               AND CAST(created_at AS INTEGER) >= CAST(?2 AS INTEGER)",
            true,
        )?;
        collect(
            "SELECT head_sha_before, head_sha_after FROM conflict_resolutions
             WHERE work_item_id = ?1 AND status = 'succeeded'
               AND CAST(created_at AS INTEGER) >= CAST(?2 AS INTEGER)",
            false,
        )?;
        let mut chain = vec![approved.to_owned()];
        let mut at = approved.to_owned();
        while at != current {
            let mut next: Vec<&str> = hops
                .iter()
                .filter(|(before, _)| *before == at)
                .map(|(_, after)| after.as_str())
                .collect();
            next.sort_unstable();
            next.dedup();
            let [after] = next[..] else {
                return Ok(None);
            };
            if chain.iter().any(|seen| seen == after) {
                return Ok(None);
            }
            chain.push(after.to_owned());
            at = after.to_owned();
        }
        Ok(Some(chain))
    }

    /// Log every merge request that has ended since the last call, and
    /// return how many there were. Each ending is logged once, with its
    /// status, reason and sentence, whichever writer made it: a trigger on
    /// `tasks`, the merge poller, a new request, or the settle step.
    pub fn trace_ended_merge_intents(&self) -> Result<usize> {
        let mut conn = self.connect()?;
        let untraced = format!("traced_at IS NULL AND status != '{MERGE_INTENT_ACTIVE}'");
        let pending: bool = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM merge_intents WHERE {untraced})"),
            [],
            |row| row.get(0),
        )?;
        if !pending {
            return Ok(0);
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending_events = PendingEvents::new();
        let ended: Vec<MergeIntent> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {INTENT_JSON} FROM merge_intents WHERE {untraced}
                 ORDER BY CAST(ended_at AS INTEGER), id"
            ))?;
            let rows = stmt.query_map([], |row| parse(0, &row.get::<_, String>(0)?))?;
            collect_rows(rows)?
        };
        tx.execute(
            &format!("UPDATE merge_intents SET traced_at = ?1 WHERE {untraced}"),
            [now_string()],
        )?;
        for intent in &ended {
            let _ = crate::merge_intent_decision::reconcile_head_move_in_tx(
                &tx,
                Some(&mut pending_events),
                &intent.work_item_id,
                None,
            )?;
        }
        commit_and_publish(tx, pending_events, self.event_bus())?;
        for intent in &ended {
            tracing::info!(
                work_item_id = %intent.work_item_id,
                pr_url = %intent.pr_url,
                intent_id = %intent.id,
                status = %intent.status,
                reason = intent.reason.as_deref().unwrap_or("unknown"),
                detail = intent.detail.as_deref().unwrap_or(""),
                approved_head_sha = intent.approved_head_sha.as_deref().unwrap_or(""),
                decided_head_sha = intent.decided_head_sha.as_deref().unwrap_or(""),
                automatic_merges = intent.automatic_merges,
                ended_at = intent.ended_at.as_deref().unwrap_or(""),
                "merge intent: request ended",
            );
        }
        Ok(ended.len())
    }

    /// Fixes the engine has started for this item since `intent` was
    /// requested, and whether one is still owed. Deferred and predicted
    /// conflict rows are records of a conflict, not attempts to resolve one.
    pub fn merge_intent_remediation(&self, intent: &MergeIntent) -> Result<MergeIntentRemediation> {
        let conn = self.connect()?;
        let count = |sql: &str| -> Result<usize> {
            Ok(
                conn.query_row(sql, params![intent.work_item_id, intent.requested_at], |row| {
                    row.get::<_, i64>(0)
                })? as usize,
            )
        };
        let ci_fixes = count(
            "SELECT COUNT(*) FROM ci_remediations
             WHERE work_item_id = ?1 AND CAST(created_at AS INTEGER) >= CAST(?2 AS INTEGER)",
        )?;
        let conflict_resolutions = count(
            "SELECT COUNT(*) FROM conflict_resolutions
             WHERE work_item_id = ?1 AND status NOT IN ('deferred', 'predicted')
               AND CAST(created_at AS INTEGER) >= CAST(?2 AS INTEGER)",
        )?;
        let review_fix_revisions = count(&format!(
            "SELECT COUNT(*) FROM tasks
             WHERE parent_task_id = ?1
               AND kind = 'revision'
               AND deleted_at IS NULL
               AND archived_at IS NULL
               AND created_via LIKE '{CREATED_VIA_PR_REVIEW_PREFIX}%'
               AND created_via NOT LIKE 'pr_review:scope%'
               AND created_via NOT LIKE '{post_merge}%'
               AND CAST(created_at AS INTEGER) >= CAST(?2 AS INTEGER)
               AND id NOT IN (
                   SELECT cleared.value
                   FROM merge_intent_review_attempts a JOIN merge_intents mi ON mi.id = a.intent_id,
                        json_each(CASE WHEN json_valid(a.detail) THEN a.detail ELSE '{{}}' END, '$.cleared_revisions') cleared
                   WHERE mi.work_item_id = ?1 AND mi.status = 'active'
                     AND a.head_sha = mi.approved_head_sha AND a.error_class = 'delta_review_approved'
               )",
            post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
        ))?;
        let base_updates: i64 = conn.query_row(
            "SELECT COUNT(*) FROM merge_freshness_updates
             WHERE work_item_id = ?1 AND pr_url = ?2 AND old_head_sha = ?3 AND result = 'updated'",
            params![intent.work_item_id, intent.pr_url, intent.approved_head_sha],
            |row| row.get(0),
        )?;
        let (fix_owed, fix_owed_age_secs) = fix_owed_on(&conn, intent)?;
        Ok(MergeIntentRemediation {
            fix_owed,
            fix_owed_age_secs,
            ci_fixes,
            conflict_resolutions,
            review_fix_revisions,
            base_updates: base_updates as usize,
        })
    }
}

impl WorkDb {
    /// End only the addressed request, retaining the external caller before
    /// entering the returned-error boundary's closure.
    #[track_caller]
    pub fn end_merge_intent(&self, intent_id: &str, end: &MergeIntentEnd) -> Result<bool> {
        let caller = std::panic::Location::caller();
        crate::lock_stats::returned((|| {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let intent = query_intent(&tx, "id = ?1", [intent_id])?;
            let ended = end_by_id_at(&tx, intent_id, end, caller, true)?;
            if ended && let Some(intent) = intent {
                let resolving: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_url = ?2
                     AND merge_queue_state = 'resolving_conflicts')",
                    params![intent.work_item_id, intent.pr_url],
                    |row| row.get(0),
                )?;
                if resolving {
                    crate::merge_conflict_merging::stop(
                        &tx,
                        &intent.work_item_id,
                        end.detail.as_deref().unwrap_or(end.reason),
                    )?;
                }
            }
            tx.commit()?;
            Ok(ended)
        })())
    }
}

#[cfg(test)]
#[path = "merge_intent_tests.rs"]
mod tests;
