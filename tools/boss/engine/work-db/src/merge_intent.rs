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

use super::*;
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_CLOSED, MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED, MERGE_INTENT_MERGED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_BLOCKED, MERGE_INTENT_REASON_CHANGES_REQUESTED, MERGE_INTENT_REASON_CI_FIX_DECLINED,
    MERGE_INTENT_REASON_MERGED, MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW, MERGE_INTENT_REASON_NEW_REQUEST,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_INTENT_REASON_PARKED, MERGE_INTENT_REASON_PR_REBOUND,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MERGE_INTENT_REASON_TASK_DELETED, MERGE_INTENT_REASON_TASK_FINISHED,
    MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX, MERGE_INTENT_SUPERSEDED, MERGE_INTENT_WITHDRAWN, MergeIntent,
};

pub(super) const MIGRATION_ID: &str = "20261118_2035_merge_intents";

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

/// `blocked_reason` values that mean the engine is fixing what ended the
/// merge attempt. Any other block is not an automatic fix's to clear.
pub(crate) const REMEDIATION_BLOCKED_REASONS: &str = "'merge_conflict', 'ci_failure', 'ci_failure_exhausted'";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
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
pub(super) fn migrate_dequeue_tracking(conn: &Connection) -> Result<()> {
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

pub(super) const REARM_MIGRATION_ID: &str = "20261201_0520_merge_intent_rearm";

/// Keep an ended request's sentence on the card until the person acts on it,
/// and make every ending traceable.
///
/// The shipped triggers took an ended sentence off the card when a later
/// revision was inserted or the PR head moved. A request that ended while
/// automatic fixes were still running therefore lost its explanation before
/// the card returned to Ready, and the card gave no sign a merge had been
/// asked for. `traced_at` lets the engine log an ending a trigger made.
pub(super) fn migrate_rearm(conn: &Connection) -> Result<()> {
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
pub(super) fn migrate_revision_cause(conn: &Connection) -> Result<()> {
    let trigger = lasting_revision_trigger().replace(
        " Review the result, then merge again.'",
        " The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'",
    );
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision; {trigger}"
    ))?;
    Ok(())
}

pub(super) const REVIEW_FIX_HOLD_MIGRATION_ID: &str = "20261210_0545_merge_intent_review_fix_hold";

/// Allow a human's active standing merge request that has been explicitly held
/// (`reason = 'waiting_for_review_fix'`) under the kill-switch flag to survive
/// automatic pre-merge PR review-finding revision insertion, while keeping
/// every other revision (including flag-off review revisions, scope-accepted
/// revisions, post-merge follow-ups, and human-requested revisions) ending the
/// request immediately.
pub(super) fn migrate_review_fix_hold(conn: &Connection) -> Result<()> {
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
    if disarmed > 0 {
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
pub(super) fn lasting_revision_trigger() -> String {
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
pub(super) fn install_journal_triggers(conn: &Connection) -> Result<()> {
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
    conn.query_row(
        &format!("SELECT {INTENT_JSON} FROM merge_intents WHERE {filter}"),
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    record_merge_intent_with_origin_in_tx(
        tx,
        work_item_id,
        pr_url,
        approved_head_sha,
        MERGE_INTENT_ORIGIN_HUMAN,
        None,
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
        None,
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
            crate::merge_blocking::persist_github_queue_departure(
                &tx,
                work_item_id,
                pr_url,
                &reason,
                event_created_at,
                head_sha,
            )?;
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
        tx.commit()?;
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
        end_owed_ci_fix(&conn, work_item_id, pr_url, why)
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
               AND CAST(created_at AS INTEGER) >= CAST(?2 AS INTEGER)",
            post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
        ))?;
        let (fix_owed, fix_owed_age_secs) = fix_owed_on(&conn, intent)?;
        Ok(MergeIntentRemediation {
            fix_owed,
            fix_owed_age_secs,
            ci_fixes,
            conflict_resolutions,
            review_fix_revisions,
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
mod tests {
    use super::*;
    use boss_protocol::{
        MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_CI_FIX_DECLINED, MERGE_INTENT_REASON_OWNER_DECLINED,
        ProposalKind, ProposalState, QueueCiEvidence, QueueCiRun, RunDoneOutcome, RunDoneProposalPayload,
    };

    const PR: &str = "https://github.com/example/repo/pull/42";

    struct Fixture {
        db: WorkDb,
        product: String,
        task: String,
    }

    /// A chore in review on [`PR`] whose last probed head is `head-1`.
    fn fixture() -> Fixture {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Merge intent");
        let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Ship it");
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_head_sha = 'head-1' WHERE id = ?1", [&task.id])
            .unwrap();
        Fixture {
            db,
            product: product.id,
            task: task.id,
        }
    }

    impl Fixture {
        fn request(&self) -> MergeIntent {
            let intent = self.db.record_merge_intent(&self.task, PR, Some("head-1")).unwrap();
            self.db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2 WHERE id = ?1",
                    [&intent.id],
                )
                .unwrap();
            self.stored(&intent.id)
        }

        fn stored(&self, id: &str) -> MergeIntent {
            query_intent(&self.db.connect().unwrap(), "id = ?1", [id])
                .unwrap()
                .unwrap()
        }

        /// What the board would put on the card.
        fn on_card(&self) -> Option<MergeIntent> {
            self.db
                .get_work_tree(&self.product)
                .unwrap()
                .chores
                .into_iter()
                .find(|task| task.id == self.task)
                .unwrap()
                .merge_intent
        }

        fn patch(&self, patch: WorkItemPatch) {
            self.db.update_work_item(&self.task, patch).unwrap();
        }

        fn revision(&self, created_via: &str) {
            self.db
                .create_revision(
                    CreateRevisionInput::builder()
                        .parent_task_id(&self.task)
                        .description(format!("Follow-up from {created_via}"))
                        .created_via(created_via)
                        .build(),
                    &FakePrStateChecker::always(PrOpenState::Open),
                )
                .unwrap();
        }
    }

    #[test]
    fn a_request_is_recorded_against_the_approved_head_and_shown_on_the_card() {
        let f = fixture();
        assert!(f.on_card().is_none(), "no request, nothing on the card");
        let intent = f.request();
        assert!(intent.is_active());
        assert_eq!(intent.approved_head_sha.as_deref(), Some("head-1"));
        assert_eq!(f.db.active_merge_intent(&f.task, PR).unwrap().unwrap().id, intent.id);
        assert_eq!(f.on_card().unwrap().id, intent.id);
        let single = match f.db.get_work_item(&f.task).unwrap() {
            WorkItem::Chore(task) | WorkItem::Task(task) => task,
            other => panic!("expected a chore, got {other:?}"),
        };
        assert_eq!(single.merge_intent.unwrap().id, intent.id, "single-item reads agree");
    }

    #[test]
    fn a_request_without_a_head_uses_the_last_probed_head() {
        let f = fixture();
        let intent = f.db.record_merge_intent(&f.task, PR, None).unwrap();
        assert_eq!(intent.approved_head_sha.as_deref(), Some("head-1"));
    }

    #[test]
    fn asking_again_supersedes_the_standing_request() {
        let f = fixture();
        let first = f.request();
        let second = f.db.record_merge_intent(&f.task, PR, Some("head-2")).unwrap();
        assert_eq!(f.stored(&first.id).status, MERGE_INTENT_SUPERSEDED);
        assert_eq!(f.on_card().unwrap().id, second.id);
        assert_eq!(f.on_card().unwrap().approved_head_sha.as_deref(), Some("head-2"));
    }

    #[test]
    fn a_failed_merge_attempt_and_its_automatic_fix_leave_the_request_standing() {
        let f = fixture();
        let intent = f.request();
        // The submission is retired when the PR leaves the queue.
        f.db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&f.task)
                .pr_url(PR)
                .head_sha("head-1")
                .build(),
            "{}",
        )
        .unwrap();
        f.db.connect()
            .unwrap()
            .execute("UPDATE github_merge_intents SET created_at = '100'", [])
            .unwrap();
        f.db.retire_github_merge_intent_on_dequeue(&f.task, PR, "head-1", 200)
            .unwrap()
            .unwrap();
        assert_eq!(
            f.db.note_merge_intent_left_queue_at_head(
                &f.task,
                PR,
                "FAILED_CHECKS",
                boss_engine_utils::epoch_time::now_epoch_secs(),
                None
            )
            .unwrap(),
            MergeQueueDeparture::Standing
        );
        // CI remediation blocks the card, spawns its revision and unblocks it.
        f.db.mark_chore_blocked_ci_failure(&f.task, PR, None).unwrap();
        assert_eq!(
            f.db.task_blocked_reason(&f.task).unwrap().as_deref(),
            Some("ci_failure")
        );
        f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"));
        f.db.clear_chore_blocked_ci_failure(&f.task, PR).unwrap();
        // So does a conflict against the base.
        f.db.mark_chore_blocked_merge_conflict(&f.task, PR).unwrap();
        assert_eq!(
            f.db.task_blocked_reason(&f.task).unwrap().as_deref(),
            Some("merge_conflict")
        );
        f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}attempt-2"));
        f.db.clear_chore_blocked_merge_conflict(&f.task, PR).unwrap();
        assert_eq!(f.db.task_blocked_reason(&f.task).unwrap(), None);
        assert!(f.stored(&intent.id).is_active());
        assert_eq!(f.on_card().unwrap().id, intent.id);
        // Exhaustion ends the merge request, unlike a repair still in progress.
        f.db.mark_chore_blocked_ci_failure_exhausted(&f.task, PR).unwrap();
        assert_eq!(
            f.db.task_blocked_reason(&f.task).unwrap().as_deref(),
            Some("ci_failure_exhausted")
        );
        f.db.clear_chore_blocked_ci_failure(&f.task, PR).unwrap();
        assert_eq!(f.stored(&intent.id).status, MERGE_INTENT_NEEDS_REVIEW);
        assert!(
            f.on_card()
                .unwrap()
                .detail
                .unwrap()
                .contains("required checks still fail")
        );
    }

    #[test]
    fn a_fix_is_owed_from_a_failed_checks_departure_until_one_is_started() {
        let f = fixture();
        let intent = f.request();
        assert_eq!(
            f.db.merge_intent_remediation(&intent).unwrap(),
            MergeIntentRemediation::default()
        );
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "failed_checks",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None,
        )
        .unwrap();
        assert!(f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
        // The rebounce pass mints the attempt, as `ci_watch` does.
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.product)
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger("mq:head-1")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha("queue-commit")
                .build(),
        )
        .unwrap()
        .unwrap();
        let remediation = f.db.merge_intent_remediation(&intent).unwrap();
        assert!(!remediation.fix_owed, "the fix that was owed has been started");
        assert_eq!(remediation.ci_fixes, 1);
        assert_eq!(remediation.conflict_resolutions, 0);
    }

    #[test]
    fn a_declined_fix_ends_the_request_when_automatic_maintenance_is_off() {
        let f = fixture();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
                [&f.product],
            )
            .unwrap();
        let intent = f.request();
        assert_eq!(
            f.db.note_merge_intent_left_queue_at_head(
                &f.task,
                PR,
                "failed_checks",
                boss_engine_utils::epoch_time::now_epoch_secs(),
                None
            )
            .unwrap(),
            MergeQueueDeparture::Standing
        );
        assert!(
            f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::MaintenanceDisabled)
                .unwrap()
        );
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_CI_FIX_DECLINED));
        assert!(
            ended.detail.unwrap().contains("automatic PR maintenance is off"),
            "the card says why the merge will not be retried"
        );
        assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());
    }

    #[test]
    fn a_declined_fix_ends_the_request_when_the_ci_fix_budget_is_spent() {
        let f = fixture();
        f.db.set_ci_attempt_budget(&f.task, Some(0)).unwrap();
        let intent = f.request();
        assert_eq!(
            f.db.note_merge_intent_left_queue_at_head(
                &f.task,
                PR,
                "failed_checks",
                boss_engine_utils::epoch_time::now_epoch_secs(),
                None
            )
            .unwrap(),
            MergeQueueDeparture::Standing
        );
        assert!(
            f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::BudgetExhausted)
                .unwrap()
        );
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(
            ended.reason.as_deref(),
            Some(boss_protocol::MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED)
        );
        assert!(ended.is_queue_ci_budget_exhausted());
        assert!(
            ended
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("CI-fix budget is spent"))
        );
        assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());
    }

    #[test]
    fn a_declined_fix_ends_the_request_when_the_same_head_already_had_a_ci_fix() {
        let f = fixture();
        f.request();
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.product)
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger("mq:head-1")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha("queue-commit")
                .build(),
        )
        .unwrap()
        .unwrap();
        f.db.connect()
            .unwrap()
            .execute("UPDATE ci_remediations SET created_at = '1'", [])
            .unwrap();
        // A new merge request of the same head, then the queue rejects it
        // again. Rebounce will not mint a second attempt for this episode.
        let second = f.request();
        assert_eq!(
            f.db.note_merge_intent_left_queue_at_head(
                &f.task,
                PR,
                "failed_checks",
                boss_engine_utils::epoch_time::now_epoch_secs(),
                None
            )
            .unwrap(),
            MergeQueueDeparture::Standing
        );
        assert!(
            f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::EpisodeAlreadyHandled)
                .unwrap()
        );
        let ended = f.stored(&second.id);
        assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
        assert!(ended.detail.unwrap().contains("already had a CI fix"));
        assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());
    }

    #[test]
    fn a_repeated_decline_after_the_fix_was_minted_leaves_the_request_standing() {
        let f = fixture();
        let intent = f.request();
        let event_time = boss_engine_utils::epoch_time::now_epoch_secs() - 1;
        // Rebounce mints the attempt for this dequeue.
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.product)
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger("mq:head-1")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha("queue-commit")
                .build(),
        )
        .unwrap()
        .unwrap();
        // Observation lagged the mint: use the event time, not the later sweep time.
        f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "failed_checks", event_time, None)
            .unwrap();
        let stamp: String =
            f.db.connect()
                .unwrap()
                .query_row(
                    "SELECT fix_owed_since FROM merge_intents WHERE id = ?1",
                    [&intent.id],
                    |row| row.get(0),
                )
                .unwrap();
        assert_eq!(stamp, event_time.to_string());
        // The next sweep sees the same episode, finds it handled, and says so.
        assert!(
            !f.db
                .decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::EpisodeAlreadyHandled)
                .unwrap()
        );
        assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_some());
        assert!(!f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
    }

    #[test]
    fn an_older_same_head_attempt_counts_as_handling_an_owed_fix() {
        let f = fixture();
        let intent = f.request();
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "failed_checks",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None,
        )
        .unwrap();
        assert!(f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
        let attempt =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.product)
                    .work_item_id(&f.task)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger("mq:head-1")
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("merge_queue_rebounce")
                    .before_commit_sha("queue-commit")
                    .build(),
            )
            .unwrap()
            .unwrap();
        // Clock skew / a row minted before the dequeue stamp still counts.
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE ci_remediations SET created_at = '1' WHERE id = ?1",
                [&attempt.id],
            )
            .unwrap();
        let remediation = f.db.merge_intent_remediation(&intent).unwrap();
        assert!(!remediation.fix_owed, "the same-head episode is already handled");
    }

    #[test]
    fn declining_an_owed_fix_from_the_rebounce_path_ends_the_request() {
        let f = fixture();
        let intent = f.request();
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "failed_checks",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None,
        )
        .unwrap();
        assert!(f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
        assert!(
            f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::Suppressed)
                .unwrap()
        );
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
        assert!(ended.detail.unwrap().contains("suppressed"));
        assert!(
            !f.db
                .decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::Suppressed)
                .unwrap(),
            "already ended"
        );
    }

    #[test]
    fn an_ended_request_stays_on_the_card_through_later_revisions_and_head_moves() {
        let ended = |f: &Fixture| {
            let intent = f.request();
            f.db.end_merge_intent(
                &intent.id,
                &MergeIntentEnd {
                    status: MERGE_INTENT_NEEDS_REVIEW,
                    reason: MERGE_INTENT_REASON_CI_FIX_DECLINED,
                    detail: Some("Review before merging again: an automatic CI fix changed the PR.".into()),
                    decided_head_sha: Some("head-1".into()),
                },
            )
            .unwrap();
            intent
        };
        // Every kind of later revision, automatic fix or not: the request is
        // still gone and the person still has to ask again.
        for created_via in [
            format!("{CREATED_VIA_CI_FIX_PREFIX}later"),
            format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}later"),
            "pr_review:exec_9".to_owned(),
            "operator".to_owned(),
        ] {
            let f = fixture();
            let intent = ended(&f);
            f.revision(&created_via);
            let shown = f.on_card().expect("the card still says why the request ended");
            assert_eq!(shown.id, intent.id, "{created_via}");
            assert_eq!(
                shown.status, MERGE_INTENT_NEEDS_REVIEW,
                "an ended request is not ended twice"
            );
            assert!(shown.detail.unwrap().contains("an automatic CI fix changed the PR"));
        }

        let f = fixture();
        let intent = ended(&f);
        f.db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&f.task])
            .unwrap();
        assert_eq!(
            f.on_card().unwrap().id,
            intent.id,
            "nor does a moved PR head take it off"
        );

        // Asking again is what replaces it.
        let again = f.request();
        assert_eq!(f.on_card().unwrap().id, again.id);
    }

    #[test]
    fn leaving_the_queue_for_a_reason_the_engine_does_not_fix_ends_the_request() {
        for reason in ["manual_removal", "queue_cleared", "something_new"] {
            let f = fixture();
            let intent = f.request();
            assert_eq!(
                f.db.note_merge_intent_left_queue_at_head(
                    &f.task,
                    PR,
                    reason,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                    None
                )
                .unwrap(),
                MergeQueueDeparture::Ended,
                "{reason}"
            );
            let ended = f.stored(&intent.id);
            assert_eq!(ended.status, MERGE_INTENT_LAPSED);
            assert_eq!(
                ended.reason.as_deref(),
                Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE)
            );
            assert!(ended.detail.unwrap().contains(reason));
            assert_eq!(f.on_card().unwrap().id, intent.id, "the card says why");
        }
        let f = fixture();
        f.request();
        assert_eq!(
            f.db.note_merge_intent_left_queue_at_head(
                &f.task,
                PR,
                "merge_conflict",
                boss_engine_utils::epoch_time::now_epoch_secs(),
                None
            )
            .unwrap(),
            MergeQueueDeparture::Standing
        );
        assert_eq!(
            f.db.note_merge_intent_left_queue_at_head(
                &f.task,
                "https://github.com/example/repo/pull/7",
                "manual_removal",
                boss_engine_utils::epoch_time::now_epoch_secs(),
                None
            )
            .unwrap(),
            MergeQueueDeparture::NoIntent
        );
    }

    #[test]
    fn dequeue_replays_cannot_replace_a_newer_obligation_or_request() {
        let f = fixture();
        let intent = f.request();
        f.db.connect()
            .unwrap()
            .execute("UPDATE merge_intents SET created_at = '10'", [])
            .unwrap();
        for time in [20, 20, 19, 10, 9] {
            f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "failed_checks", time, None)
                .unwrap();
        }
        let stamp: String =
            f.db.connect()
                .unwrap()
                .query_row(
                    "SELECT fix_owed_since FROM merge_intents WHERE id = ?1",
                    [&intent.id],
                    |row| row.get(0),
                )
                .unwrap();
        assert_eq!(stamp, "20");
        f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "manual_removal", 19, None)
            .unwrap();
        assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_some());
        let replacement = f.request();
        f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "manual_removal", 20, None)
            .unwrap();
        assert_eq!(
            f.db.active_merge_intent(&f.task, PR).unwrap().unwrap().id,
            replacement.id
        );
    }

    #[test]
    fn upgrading_revision_triggers_keeps_the_new_ending_on_the_card() {
        let f = fixture();
        let intent = f.request();
        let conn = f.db.connect().unwrap();
        // Recreate the shipped trigger pair, then apply the new migration.
        migrate(&conn).unwrap();
        migrate_dequeue_tracking(&conn).unwrap();
        let clear_triggers: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'merge_intents_clear_ended_on_revision'",
            [], |row| row.get(0)
        ).unwrap();
        assert_eq!(clear_triggers, 0);
        drop(conn);
        f.revision("operator");
        assert_eq!(f.on_card().unwrap().id, intent.id);
        assert_eq!(f.stored(&intent.id).status, MERGE_INTENT_INVALIDATED);
    }

    #[test]
    fn a_revision_that_is_not_an_automatic_fix_ends_the_request() {
        for created_via in [
            "pr_review:exec_1",
            "cli",
            "operator",
            "guide-comment:series_1",
            "progression:exec_2",
        ] {
            let f = fixture();
            let intent = f.request();
            f.revision(created_via);
            let ended = f.stored(&intent.id);
            assert_eq!(ended.status, MERGE_INTENT_INVALIDATED, "{created_via}");
            assert_eq!(
                ended.reason.as_deref(),
                Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
            );
            assert_eq!(f.on_card().unwrap().id, intent.id, "the card says why");
            let sentence = ended.detail.unwrap();
            assert_eq!(
                sentence.contains("the automatic review asked for changes"),
                created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX),
                "{created_via}: {sentence}"
            );
            assert!(sentence.ends_with("Review the result, then merge again."), "{sentence}");
        }
    }

    #[test]
    fn moving_the_card_or_rebinding_its_pr_withdraws_the_request() {
        let f = fixture();
        let intent = f.request();
        f.patch(WorkItemPatch {
            status: Some("active".into()),
            ..Default::default()
        });
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_WITHDRAWN);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW));
        f.patch(WorkItemPatch {
            status: Some("in_review".into()),
            ..Default::default()
        });
        assert!(f.on_card().is_none(), "returning to review does not bring it back");
        assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());

        let intent = f.request();
        f.patch(WorkItemPatch {
            pr_url: Some("https://github.com/example/repo/pull/43".into()),
            ..Default::default()
        });
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_WITHDRAWN);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_PR_REBOUND));
        assert!(f.on_card().is_none());
    }

    #[test]
    fn parking_ends_the_request_for_the_item_and_for_a_parked_project() {
        let f = fixture();
        let intent = f.request();
        f.db.park_work_item_as_actor(&f.task, true, Some("later"), "human")
            .unwrap();
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_PARKED));
        f.db.park_work_item_as_actor(&f.task, false, None, "human").unwrap();
        assert!(
            f.db.active_merge_intent(&f.task, PR).unwrap().is_none(),
            "un-parking does not revive it"
        );
        assert_eq!(f.on_card().unwrap().id, intent.id, "the un-parked card says why");

        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Parked project").id;
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(&product)
                    .name("Later")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap()
            .id;
        let task = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(&product)
                    .project_id(&project)
                    .name("Member")
                    .autostart(false)
                    .build(),
            )
            .unwrap()
            .id;
        db.update_work_item(
            &task,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let intent = db.record_merge_intent(&task, PR, Some("head-1")).unwrap();
        db.park_work_item_as_actor(&project, true, None, "human").unwrap();
        let ended = query_intent(&db.connect().unwrap(), "id = ?1", [&intent.id])
            .unwrap()
            .unwrap();
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_PARKED));
    }

    #[test]
    fn requested_changes_and_unrelated_blocks_end_the_request() {
        let f = fixture();
        let intent = f.request();
        f.db.update_task_pr_poll_state(
            &f.task,
            PrPollStateInput {
                caller: "merge_intent_test",
                ci_required_state: "success",
                review_required_state: "changes_requested",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("head-1"),
                ..Default::default()
            },
        )
        .unwrap();
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_CHANGES_REQUESTED));

        let f = fixture();
        let intent = f.request();
        f.patch(WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some("dependency".into()),
            ..Default::default()
        });
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_BLOCKED));
    }

    #[test]
    fn an_observed_merge_ends_the_request_as_merged_before_the_card_finishes() {
        let f = fixture();
        let intent = f.request();
        f.db.retire_github_merge_intent(&f.task, PR, "merged").unwrap();
        f.db.mark_chore_pr_merged(&f.task, PR).unwrap();
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_MERGED);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_MERGED));

        // A late probe of a PR the item is no longer bound to ends nothing.
        let f = fixture();
        let intent = f.request();
        f.db.retire_github_merge_intent(&f.task, "https://github.com/example/repo/pull/7", "merged")
            .unwrap();
        assert!(f.stored(&intent.id).is_active());

        // A card finished some other way still ends its request.
        let f = fixture();
        let intent = f.request();
        f.db.mark_chore_pr_closed_unmerged(&f.task, PR).unwrap();
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_CLOSED);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_TASK_FINISHED));
    }

    #[test]
    fn ending_by_id_never_touches_the_request_that_replaced_it() {
        let f = fixture();
        let first = f.request();
        let second = f.request();
        let end = MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_OWNER_DECLINED,
            detail: Some("The PR changed.".into()),
            decided_head_sha: Some("head-2".into()),
        };
        assert!(!f.db.end_merge_intent(&first.id, &end).unwrap(), "already superseded");
        assert!(f.stored(&second.id).is_active());
        assert!(f.db.end_merge_intent(&second.id, &end).unwrap());
        let shown = f.on_card().unwrap();
        assert_eq!(shown.id, second.id);
        assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(shown.decided_head_sha.as_deref(), Some("head-2"));
        assert_eq!(shown.detail.as_deref(), Some("The PR changed."));
        assert!(shown.ended_at.is_some());
    }

    #[test]
    fn writes_to_the_table_are_journaled_as_board_input_changes() {
        let f = fixture();
        let conn = f.db.connect().unwrap();
        let journaled = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM board_changes WHERE source = 'merge_intents' AND item_id = ?1",
                [&f.task],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(journaled(&conn), 0);
        drop(conn);
        let intent = f.request();
        let conn = f.db.connect().unwrap();
        let after_request = journaled(&conn);
        assert!(after_request > 0);
        drop(conn);
        f.db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_LAPSED,
                reason: MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
                detail: None,
                decided_head_sha: None,
            },
        )
        .unwrap();
        assert!(journaled(&f.db.connect().unwrap()) > after_request);
    }

    #[test]
    fn upgrading_to_lasting_endings_keeps_sentences_and_marks_history_traced() {
        let f = fixture();
        let old = f.request();
        f.db.end_merge_intent(
            &old.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_LAPSED,
                reason: MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
                detail: Some("Merge again when ready.".into()),
                decided_head_sha: Some("head-1".into()),
            },
        )
        .unwrap();
        let standing = f.request();
        let conn = f.db.connect().unwrap();
        // Rebuild the schema as shipped before this migration, with one
        // request that ended long ago and one still standing.
        migrate(&conn).unwrap();
        migrate_dequeue_tracking(&conn).unwrap();
        conn.execute_batch(
            "DROP INDEX merge_intents_untraced_idx;
             ALTER TABLE merge_intents DROP COLUMN traced_at;",
        )
        .unwrap();
        let journaled_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM board_changes", [], |row| row.get(0))
            .unwrap();

        migrate_rearm(&conn).unwrap();

        let triggers: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name IN ('tasks', 'merge_intents') AND name LIKE '%merge_intents%' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            triggers,
            [
                "board_changes_merge_intents_DELETE",
                "board_changes_merge_intents_INSERT",
                "board_changes_merge_intents_UPDATE",
                "merge_intents_end_automatic_on_head_move",
                "merge_intents_end_on_revision",
                "merge_intents_follow_task",
            ],
            "the card-clearing head-move trigger is gone and the board journal is whole"
        );
        let journaled_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM board_changes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            journaled_after, journaled_before,
            "marking history traced is not a board change"
        );
        let traced = |id: &str| -> Option<String> {
            conn.query_row("SELECT traced_at FROM merge_intents WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .unwrap()
        };
        assert!(
            traced(&old.id).is_some(),
            "a request that ended before the upgrade is history"
        );
        assert!(
            traced(&standing.id).is_none(),
            "a standing request has nothing to trace yet"
        );
        drop(conn);
        assert_eq!(
            f.db.trace_ended_merge_intents().unwrap(),
            0,
            "history is not logged as news"
        );

        // The upgraded trigger ends the standing request and later fixes
        // leave its sentence alone.
        f.revision("pr_review:exec_1");
        f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}later"));
        let shown = f.on_card().unwrap();
        assert_eq!(shown.id, standing.id);
        assert_eq!(shown.status, MERGE_INTENT_INVALIDATED);
        assert_eq!(f.db.trace_ended_merge_intents().unwrap(), 1);
    }

    #[test]
    fn every_ending_is_logged_once_with_its_reason_whoever_made_it() {
        let log = crate::test_support::TraceLog::default();
        {
            let _capturing = log.install();
            // Ended by a trigger on `tasks`, which cannot log.
            let by_trigger = fixture();
            by_trigger.request();
            by_trigger.revision("pr_review:exec_1");
            assert_eq!(by_trigger.db.trace_ended_merge_intents().unwrap(), 1);
            assert_eq!(by_trigger.db.trace_ended_merge_intents().unwrap(), 0, "logged once");

            // Ended by the engine, and replaced by a new request.
            let by_engine = fixture();
            let first = by_engine.request();
            by_engine
                .db
                .end_merge_intent(
                    &first.id,
                    &MergeIntentEnd {
                        status: MERGE_INTENT_NEEDS_REVIEW,
                        reason: MERGE_INTENT_REASON_OWNER_DECLINED,
                        detail: Some("Review before merging again: the PR changed.".into()),
                        decided_head_sha: Some("head-2".into()),
                    },
                )
                .unwrap();
            by_engine.request();
            by_engine.request();
            assert_eq!(by_engine.db.trace_ended_merge_intents().unwrap(), 2);
            assert_eq!(by_engine.db.trace_ended_merge_intents().unwrap(), 0);
        }
        assert_eq!(
            log.count(&[
                "merge intent: request ended",
                MERGE_INTENT_INVALIDATED,
                MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
                "the automatic review asked for changes",
            ]),
            1
        );
        assert_eq!(
            log.count(&[
                "merge intent: request ended",
                MERGE_INTENT_REASON_OWNER_DECLINED,
                "head-2",
            ]),
            1
        );
        assert_eq!(
            log.count(&[
                "merge intent: request ended",
                MERGE_INTENT_SUPERSEDED,
                MERGE_INTENT_REASON_NEW_REQUEST,
            ]),
            1
        );
        assert_eq!(log.count(&["merge intent: request ended"]), 3);
    }

    #[test]
    fn an_automatic_fix_revision_is_logged_as_keeping_the_request() {
        let log = crate::test_support::TraceLog::default();
        {
            let _capturing = log.install();
            let f = fixture();
            f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}no-request"));
            f.request();
            f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"));
            f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}attempt-2"));
            f.revision("pr_review:exec_1");
            f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}after-it-ended"));
        }
        let kept = "merge intent: request kept; an automatic fix revision started for it";
        assert_eq!(log.count(&[kept]), 2, "only while a request stands");
        assert_eq!(log.count(&[kept, "ci-fix:attempt-1"]), 1);
        assert_eq!(log.count(&[kept, "merge-conflict:attempt-2"]), 1);
    }

    #[test]
    fn a_merge_requested_again_is_recorded_against_the_standing_request() {
        let f = fixture();
        let intent = f.request();
        assert_eq!(
            f.db.record_merge_intent_rearm(&intent.id, "head-2").unwrap(),
            MergeIntentRearm::Recorded { automatic_merges: 1 }
        );
        let standing = f.stored(&intent.id);
        assert!(standing.is_active(), "the same request, on its next attempt");
        assert_eq!(
            standing.approved_head_sha.as_deref(),
            Some("head-1"),
            "what the person approved"
        );
        assert_eq!(
            standing.decided_head_sha.as_deref(),
            Some("head-2"),
            "what was merged instead"
        );
        assert_eq!(standing.automatic_merges, 1);
        let submitted = f.db.get_active_github_merge_intent(&f.task, PR).unwrap().unwrap();
        assert_eq!(submitted.head_sha, "head-2");
        let queued: Option<String> =
            f.db.connect()
                .unwrap()
                .query_row("SELECT merge_queue_state FROM tasks WHERE id = ?1", [&f.task], |row| {
                    row.get(0)
                })
                .unwrap();
        assert_eq!(queued.as_deref(), Some("queued"), "the card is back in Merging");
        assert_eq!(f.on_card().unwrap().automatic_merges, 1);
    }

    #[test]
    fn a_merge_requested_again_is_not_recorded_for_a_request_that_no_longer_stands() {
        // The person asked again meanwhile: their request owns the merge.
        let f = fixture();
        let first = f.request();
        let second = f.request();
        assert_eq!(
            f.db.record_merge_intent_rearm(&first.id, "head-2").unwrap(),
            MergeIntentRearm::Superseded
        );
        assert_eq!(f.stored(&second.id).automatic_merges, 0);
        assert!(f.db.get_active_github_merge_intent(&f.task, PR).unwrap().is_none());

        // The request ended meanwhile: nobody is asking for the merge.
        let f = fixture();
        let intent = f.request();
        f.db.park_work_item_as_actor(&f.task, true, Some("later"), "human")
            .unwrap();
        assert_eq!(
            f.db.record_merge_intent_rearm(&intent.id, "head-2").unwrap(),
            MergeIntentRearm::Ended
        );
        assert!(f.db.get_active_github_merge_intent(&f.task, PR).unwrap().is_none());
        assert_eq!(f.stored(&intent.id).automatic_merges, 0);
        assert_eq!(
            f.db.record_merge_intent_rearm("mi_unknown", "head-2").unwrap(),
            MergeIntentRearm::Ended
        );
    }

    impl Fixture {
        /// A conflict resolution that started from `before`.
        fn conflict_from(&self, before: &str) -> String {
            self.db
                .insert_conflict_resolution(
                    ConflictResolutionInsertInput::builder()
                        .product_id(&self.product)
                        .work_item_id(&self.task)
                        .pr_url(PR)
                        .pr_number(42)
                        .head_branch("feature")
                        .base_branch("main")
                        .base_sha_at_trigger(format!("base-{before}"))
                        .head_sha_before(before)
                        .build(),
                )
                .unwrap()
                .unwrap()
                .id
        }

        /// A PR-branch CI fix that started from `before`.
        fn ci_fix_from(&self, before: &str) -> String {
            self.db
                .insert_ci_remediation(
                    CiRemediationInsertInput::builder()
                        .product_id(&self.product)
                        .work_item_id(&self.task)
                        .pr_url(PR)
                        .pr_number(42)
                        .head_branch("feature")
                        .head_sha_at_trigger(before)
                        .attempt_kind("fix")
                        .consumes_budget(1)
                        .failed_checks("[]")
                        .failure_kind("pr_branch_ci")
                        .build(),
                )
                .unwrap()
                .unwrap()
                .id
        }
    }

    #[test]
    fn the_head_chain_needs_every_step_from_the_approved_head_to_the_current_one() {
        let f = fixture();
        let intent = f.request();
        let chain = |head: &str| f.db.merge_intent_head_chain(&intent, Some(head)).unwrap();
        assert_eq!(chain("head-1"), Some(vec!["head-1".to_owned()]), "nothing moved");
        assert_eq!(chain("head-2"), None, "a move with no fix to account for it");

        // A conflict resolution that failed without pushing accounts for nothing.
        let failed = f.conflict_from("head-1");
        f.db.mark_conflict_resolution_failed(&failed, "worker_gave_up").unwrap();
        assert_eq!(chain("head-9"), None, "an outside push after a failed attempt");

        // Started but never finished: no head was produced either.
        f.ci_fix_from("head-1");
        assert_eq!(chain("head-9"), None);
    }

    #[test]
    fn a_verified_requeue_hop_is_accounted_for() {
        let f = fixture();
        const FROM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const TO: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const QUEUE: &str = "cccccccccccccccccccccccccccccccccccccccc";
        let intent = f.db.record_merge_intent(&f.task, PR, Some(FROM)).unwrap();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2 WHERE id = ?1",
                [&intent.id],
            )
            .unwrap();
        let intent = f.stored(&intent.id);
        let ci =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.product)
                    .work_item_id(&f.task)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(format!("mq:{FROM}"))
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks(r#"[{"name":"bazel-build-test","target_url":"https://buildkite.com/example/1"}]"#)
                    .failure_kind("merge_queue_rebounce")
                    .before_commit_sha(QUEUE)
                    .build(),
            )
            .unwrap()
            .unwrap();
        let revision =
            f.db.create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&f.task)
                    .description("queue fix")
                    .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", ci.id))
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        f.db.set_ci_remediation_revision_task_id(&ci.id, &revision.id).unwrap();
        let execution = crate::test_support::create_ready_chore_execution(&f.db, revision.id.clone());
        let now = chrono::DateTime::from_timestamp(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
            0,
        )
        .unwrap()
        .to_rfc3339();
        let payload = RunDoneProposalPayload {
            outcome: RunDoneOutcome::Delivered,
            summary: "Verified and requeued".into(),
            question: None,
            queue_ci_evidence: Some(
                QueueCiEvidence::builder()
                    .main_sha("dddddddddddddddddddddddddddddddddddddddd")
                    .verified_head_sha(TO)
                    .queue_sha(QUEUE)
                    .queue_base_sha("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
                    .runs(vec![QueueCiRun {
                        check_name: "bazel-build-test".into(),
                        source_url: "https://buildkite.com/example/1".into(),
                        command: "bazel test //tools/boss/engine/core:engine_lib_test".into(),
                        exit_code: 0,
                        output: "passed".into(),
                        coverage: "whole job".into(),
                    }])
                    .queue_entry_id("MQE_receipt")
                    .queue_entry_enqueued_at(now)
                    .build(),
            ),
            superseded_by: None,
        };
        let applied =
            f.db.submit_worker_proposal(crate::SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &revision.id,
                kind: ProposalKind::RunDone,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "verified-requeue",
            })
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(
            applied.state,
            ProposalState::Applied,
            "{}",
            applied.decision_reason.unwrap_or_default()
        );
        assert_eq!(
            f.db.get_ci_remediation(&ci.id)
                .unwrap()
                .unwrap()
                .failure_reason
                .as_deref(),
            Some("verified_requeue")
        );
        assert_eq!(
            f.db.merge_intent_head_chain(&intent, Some(TO)).unwrap(),
            Some(vec![FROM.to_owned(), TO.to_owned()])
        );
    }

    #[test]
    fn a_push_beside_a_successful_fix_is_not_accounted_for() {
        let f = fixture();
        let intent = f.request();
        let conflict = f.conflict_from("head-1");
        f.db.mark_conflict_resolution_succeeded(&conflict, Some("head-2"))
            .unwrap();
        let ci = f.ci_fix_from("head-2");
        f.db.mark_ci_remediation_succeeded(&ci, Some("head-3")).unwrap();
        let chain = |head: &str| f.db.merge_intent_head_chain(&intent, Some(head)).unwrap();
        assert_eq!(
            chain("head-3"),
            Some(vec!["head-1".to_owned(), "head-2".to_owned(), "head-3".to_owned()])
        );
        assert_eq!(chain("head-2").unwrap().len(), 2, "a shorter prefix is also a chain");
        assert_eq!(chain("head-4"), None, "someone pushed after the last fix");
        assert_eq!(f.db.merge_intent_head_chain(&intent, None).unwrap(), None);
    }

    #[test]
    fn the_review_clears_a_head_only_with_a_clean_verdict_or_a_no_op_skip() {
        use crate::{
            REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            REVIEW_GATE_OUTCOME_GAVE_UP, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        };
        let verdict = |f: &Fixture, head: &str, gate_outcome: &'static str| {
            let execution =
                f.db.create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&f.task)
                        .kind(ExecutionKind::PrReview)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let conn = f.db.connect().unwrap();
            WorkDb::insert_review_verdict_in_tx(
                &conn,
                &execution.id,
                &f.task,
                &ReviewVerdictInput {
                    head_sha: Some(head.to_owned()),
                    findings_count: 0,
                    revision_warranted: false,
                    gate_outcome,
                },
            )
            .unwrap();
        };
        let unchanged = ["head-1".to_owned()];
        let clearance = |f: &Fixture| f.db.merge_intent_review_clearance(&f.task, Some(&unchanged)).unwrap();

        let f = fixture();
        assert_eq!(clearance(&f), MergeIntentReviewClearance::NotCleared, "never reviewed");
        // A verdict for a head the PR has moved past says nothing about this one.
        verdict(&f, "head-0", REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
        assert_eq!(clearance(&f), MergeIntentReviewClearance::NotCleared);

        for (gate_outcome, expected) in [
            (
                REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
                MergeIntentReviewClearance::ReviewedClean,
            ),
            (
                REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
                MergeIntentReviewClearance::NothingToReview,
            ),
            (
                REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
                MergeIntentReviewClearance::NotCleared,
            ),
            (
                REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
                MergeIntentReviewClearance::NotCleared,
            ),
            (REVIEW_GATE_OUTCOME_GAVE_UP, MergeIntentReviewClearance::NotCleared),
        ] {
            let f = fixture();
            verdict(&f, "head-1", gate_outcome);
            assert_eq!(clearance(&f), expected, "{gate_outcome}");
        }

        // Findings at the head are not cleared by a later skip of that head.
        let f = fixture();
        verdict(&f, "head-1", REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);
        verdict(&f, "head-1", REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
        assert_eq!(clearance(&f), MergeIntentReviewClearance::NotCleared);
    }
}
