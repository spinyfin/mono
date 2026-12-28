//! `trunk_merge_intents` DAO: the standing record that a `trunk_queue`
//! product's PR was submitted to Trunk's merge queue via the merge button.
//!
//! One active row per work item is the poller's tracking anchor and the
//! standing record that this merge was approved by a human click — that
//! record is what authorizes automatic resubmission after an eviction is
//! fixed, so a fix does not require a fresh click (see the design's "Entry
//! state machine"). The partial unique index on `(work_item_id) WHERE status =
//! 'active'` is the dedup gate: [`WorkDb::insert_trunk_merge_intent`] uses
//! `INSERT OR IGNORE`, so a second merge click while an intent is already
//! active returns `Ok(None)` rather than a second row — mirroring the
//! `ci_remediations` dedup idiom.
//!
//! See `trunk-merge-queue-integration-queue-backed-merges-merging-ui.md`
//! §"The merge verb: submit + standing merge intent".

use super::*;

/// Boss-synthesized `trunk_merge_intents.last_trunk_state` sentinels. Trunk
/// never writes these; they are namespaced `boss:` so they cannot collide
/// with a real (or future) Trunk state string.
pub const TRUNK_INTENT_AWAITING_RESUBMIT: &str = "boss:awaiting_resubmit";
pub const TRUNK_INTENT_SUPERSEDED_BY_CONFLICT: &str = "boss:superseded_by_conflict";
pub const TRUNK_INTENT_SUBMIT_FAILED: &str = "boss:submit_failed";
/// Merge-click CI rebase whose rebased head is still red: the poller must
/// `cancelPullRequest` and only then retire the intent, so Trunk does not
/// keep a PR Boss has already stopped tracking.
pub const TRUNK_INTENT_WITHDRAW: &str = "boss:withdraw";
/// A review fix holds the merge request: the poller owes `cancelPullRequest`,
/// and keeps the intent so the PR can be submitted again.
pub const TRUNK_INTENT_HELD_FOR_REVIEW: &str = "boss:held_for_review";
/// The held submission is confirmed out of Trunk's queue and waits for the
/// hold to be released.
pub const TRUNK_INTENT_HELD_CANCELLED: &str = "boss:held_for_review_cancelled";

/// Whether a review-fix hold owns this submission, cancelled yet or not.
pub fn is_trunk_intent_held_for_review(state: Option<&str>) -> bool {
    matches!(state, Some(TRUNK_INTENT_HELD_FOR_REVIEW | TRUNK_INTENT_HELD_CANCELLED))
}

/// One `trunk_merge_intents` row.
///
/// `bon::Builder` is kept here even though nothing constructs one today
/// (this is a DB-read return type, produced only by
/// [`map_trunk_merge_intent`]): checkleft's `rust/giant-structs` check
/// mandates the builder derive on any struct with more than 5 named
/// fields, and this one has more than 5 — mirrors the same rationale on
/// `TrunkPullRequest`/`TrunkQueue` in `boss_trunk_client::models`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct TrunkMergeIntent {
    pub id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_number: i64,
    /// `"<owner>/<name>"` — the GitHub repo slug Trunk's API addresses.
    pub repo: String,
    pub target_branch: String,
    /// `active` | `merged` | `cancelled` | `exhausted`. Only `active` is
    /// written by this task; the terminal transitions belong to the
    /// queue poller and eviction/resubmit flows (design tasks 5-7).
    pub status: String,
    /// The most recent Trunk PR state observed by the poller
    /// (`pending`/`testing`/…). `None` until the poller's first probe.
    pub last_trunk_state: Option<String>,
    pub last_trunk_state_at: Option<String>,
    /// How many times `submitPullRequest` has been called for this
    /// intent — `1` after the initial submit, incremented on each
    /// auto-resubmit.
    pub submit_count: i64,
    pub created_at: String,
    /// The PR head sha whose Trunk merge-queue check
    /// `boss_engine::trunk_queue_adopt` observed when it adopted a queue
    /// episode Boss did not submit. `None` for every intent created by the
    /// merge verb, so this doubles as the "who started this episode?"
    /// provenance marker.
    pub adopted_at_head_sha: Option<String>,
    /// The `completedAt` of that Trunk check run, verbatim RFC 3339. Paired
    /// with [`Self::adopted_at_head_sha`] this is the adoption idempotency
    /// key: the head sha alone identifies a *commit*, and a commit can host
    /// more than one queue episode, so keying on it alone would decline
    /// every eviction after the first. `None` alongside a `None` head sha
    /// for merge-verb intents, and also `None` on the rare adopted episode
    /// whose leaf reported no `completedAt`.
    pub adopted_at_check_completed_at: Option<String>,
}

/// Pre-insert payload for [`WorkDb::insert_trunk_merge_intent`].
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct TrunkMergeIntentInsertInput {
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_number: i64,
    pub repo: String,
    pub target_branch: String,
    /// Set only by `boss_engine::trunk_queue_adopt`, to the PR head sha
    /// carrying the failed Trunk merge-queue check. Left unset by the merge
    /// verb — see [`TrunkMergeIntent::adopted_at_head_sha`].
    pub adopted_at_head_sha: Option<String>,
    /// Set only by `boss_engine::trunk_queue_adopt`, to that check run's
    /// `completedAt` — see [`TrunkMergeIntent::adopted_at_check_completed_at`].
    pub adopted_at_check_completed_at: Option<String>,
    /// Optional initial `last_trunk_state` written atomically in the same
    /// `INSERT OR IGNORE` transaction (e.g. `TRUNK_INTENT_SUPERSEDED_BY_CONFLICT`
    /// so the poller never observes a fresh intent with `NULL` state).
    pub initial_trunk_state: Option<String>,
}

/// One `active` intent joined with the two facts about its task the
/// Trunk queue poller needs and the intent row itself doesn't carry:
/// the product the card belongs to (for `work_item_changed` publishes
/// and attention items) and the task's current status (so an intent
/// whose task already reached a terminal status is retired instead of
/// polled forever).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTrunkMergeIntent {
    pub intent: TrunkMergeIntent,
    pub product_id: String,
    pub task_status: String,
    /// The card is tombstoned; listed only because a cancel is still owed.
    pub task_deleted: bool,
}

const TRUNK_MERGE_INTENT_COLUMNS: &str = "id, work_item_id, pr_url, pr_number, repo, target_branch, status, \
     last_trunk_state, last_trunk_state_at, submit_count, created_at, adopted_at_head_sha, \
     adopted_at_check_completed_at";

fn map_trunk_merge_intent(row: &Row<'_>) -> rusqlite::Result<TrunkMergeIntent> {
    Ok(TrunkMergeIntent {
        id: row.get(0)?,
        work_item_id: row.get(1)?,
        pr_url: row.get(2)?,
        pr_number: row.get(3)?,
        repo: row.get(4)?,
        target_branch: row.get(5)?,
        status: row.get(6)?,
        last_trunk_state: row.get(7)?,
        last_trunk_state_at: row.get(8)?,
        submit_count: row.get(9)?,
        created_at: row.get(10)?,
        adopted_at_head_sha: row.get(11)?,
        adopted_at_check_completed_at: row.get(12)?,
    })
}

pub(crate) fn insert_trunk_merge_intent_in_tx(
    conn: &Connection,
    input: &TrunkMergeIntentInsertInput,
    submit_count: i64,
) -> Result<Option<TrunkMergeIntent>> {
    let id = next_id("tmi");
    let now = now_string();
    let initial_state_at = input.initial_trunk_state.as_ref().map(|_| now.as_str());
    let rows = conn.execute(
        "INSERT OR IGNORE INTO trunk_merge_intents
            (id, work_item_id, pr_url, pr_number, repo, target_branch, status,
             last_trunk_state, last_trunk_state_at, submit_count, created_at,
             adopted_at_head_sha, adopted_at_check_completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            id,
            input.work_item_id,
            input.pr_url,
            input.pr_number,
            input.repo,
            input.target_branch,
            input.initial_trunk_state,
            initial_state_at,
            submit_count,
            now,
            input.adopted_at_head_sha,
            input.adopted_at_check_completed_at,
        ],
    )?;
    if rows == 0 {
        return Ok(None);
    }
    let inserted = query_trunk_merge_intent(conn, &id)?
        .with_context(|| format!("unknown trunk_merge_intent after insert: {id}"))?;
    Ok(Some(inserted))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Insert a fresh `active` `trunk_merge_intents` row for `input`.
    ///
    /// `INSERT OR IGNORE` against the partial unique index on
    /// `(work_item_id) WHERE status = 'active'`: returns `Ok(None)` when an
    /// active intent already exists for this work item — the caller's
    /// duplicate-click no-op path — rather than a second row.
    pub fn insert_trunk_merge_intent(&self, input: TrunkMergeIntentInsertInput) -> Result<Option<TrunkMergeIntent>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let inserted = insert_trunk_merge_intent_in_tx(&tx, &input, 1)?;
        tx.commit()?;
        Ok(inserted)
    }

    /// The active `trunk_merge_intents` row for `work_item_id`, if any.
    pub fn get_active_trunk_merge_intent(&self, work_item_id: &str) -> Result<Option<TrunkMergeIntent>> {
        let conn = self.connect()?;
        query_active_trunk_merge_intent(&conn, work_item_id)
    }

    /// Flip an active intent to [`TRUNK_INTENT_AWAITING_RESUBMIT`] when its
    /// current `last_trunk_state` is one of `allowed_from`. A no-op when there
    /// is no active intent or it is in a different sub-state.
    pub fn mark_active_trunk_intent_awaiting_resubmit(
        &self,
        work_item_id: &str,
        allowed_from: &[&str],
    ) -> Result<bool> {
        let conn = self.connect()?;
        mark_active_trunk_intent_awaiting_resubmit_in_tx(&conn, work_item_id, allowed_from)
    }

    /// Every `active` intent whose task is still live, oldest first.
    ///
    /// The Trunk queue poller's per-cycle candidate list: it groups these
    /// by `(repo, target_branch)` and issues one `getQueue` per group.
    /// Ordering is `created_at` then `id` so the group's anchor row — the
    /// work item a queue-level attention item attaches to — is stable
    /// across sweeps rather than hash-order dependent.
    ///
    /// Tombstoned tasks are excluded (nothing to render or remediate) unless
    /// their submission still has to be withdrawn or cancelled for a hold. Tasks that reached a terminal status are deliberately
    /// *included* so the poller can retire their now-moot intents; it
    /// filters them out before deciding which queues to probe.
    ///
    /// This list is the Trunk queue poller's *entire* candidate set, which
    /// is why `boss_engine::trunk_queue_adopt` exists: while the merge verb was
    /// the only writer of this table, an episode a human started through
    /// Trunk's own affordance was enumerated by nobody and its eviction was
    /// remediated by nobody. Adopted rows join this list on equal terms.
    pub fn list_active_trunk_merge_intents(&self) -> Result<Vec<ActiveTrunkMergeIntent>> {
        let conn = self.connect()?;
        // Spelled out rather than derived from `TRUNK_MERGE_INTENT_COLUMNS`:
        // `map_trunk_merge_intent` reads by ordinal, so the join's three extra
        // columns must land at index 13..=15 and the intent's own must stay in
        // exactly their declared order.
        let ended_cards = crate::merge_end_withdrawal::ENABLED_SQL;
        let mut stmt = conn.prepare(&format!(
            "SELECT i.id, i.work_item_id, i.pr_url, i.pr_number, i.repo, i.target_branch, i.status,
                    i.last_trunk_state, i.last_trunk_state_at, i.submit_count, i.created_at,
                    i.adopted_at_head_sha, i.adopted_at_check_completed_at,
                    t.product_id, t.status, t.deleted_at IS NOT NULL
             FROM trunk_merge_intents i
             JOIN tasks t ON t.id = i.work_item_id
             WHERE i.status = 'active'
               AND (t.deleted_at IS NULL
                 OR (i.last_trunk_state = '{TRUNK_INTENT_WITHDRAW}' AND {ended_cards})
                 OR i.last_trunk_state = '{TRUNK_INTENT_HELD_FOR_REVIEW}')
             ORDER BY i.created_at ASC, i.id ASC"
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok(ActiveTrunkMergeIntent {
                intent: map_trunk_merge_intent(row)?,
                product_id: row.get(13)?,
                task_status: row.get(14)?,
                task_deleted: row.get(15)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Whether this exact Trunk queue *episode* — identified by the PR head
    /// sha it ran on together with the `completedAt` of the check run that
    /// concluded it — has already been adopted, regardless of what became of
    /// the resulting intent.
    ///
    /// Deliberately *not* scoped to `status = 'active'`: the whole point is
    /// to stop re-adopting an episode whose intent has since been retired.
    /// Without that, a head whose Trunk check stays failed (an episode the
    /// poller retired as `cancelled`, say) would be re-adopted on every
    /// sweep, and the retire path's Review snap-back and attention item
    /// would re-fire each time.
    ///
    /// Both halves of the key are load-bearing:
    ///
    ///   - The **head sha** keeps the guard episode-scoped rather than
    ///     permanent: a fix that lands moves the head, and the next eviction
    ///     adopts again exactly as it should.
    ///   - The **check `completedAt`** keeps it from being *over*-scoped. A
    ///     commit is not an episode: a human can cancel a queue entry and
    ///     re-check the box, or requeue after the base-mismatch retire whose
    ///     attention item tells them to, all on an unchanged head. Trunk
    ///     concludes a new check run for each attempt, so the second
    ///     eviction is a distinct key and is adopted, where a head-only key
    ///     would have declined it silently forever.
    ///
    /// `completed_at` is matched with `IS`, not `=`, so `None` compares
    /// equal to a stored `NULL` rather than to nothing: an episode whose
    /// leaf reported no `completedAt` is still adopted exactly once instead
    /// of every sweep.
    pub fn trunk_merge_intent_adopted_at_episode(
        &self,
        work_item_id: &str,
        head_sha: &str,
        completed_at: Option<&str>,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let exists: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM trunk_merge_intents
                 WHERE work_item_id = ?1
                   AND adopted_at_head_sha = ?2
                   AND adopted_at_check_completed_at IS ?3
             )",
            params![work_item_id, head_sha, completed_at],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Record the Trunk PR state the poller just observed for an intent.
    ///
    /// Returns `true` when the stored `last_trunk_state` actually moved,
    /// so the caller can log a transition (and skip event churn) rather
    /// than treating every sweep as news. `last_trunk_state_at` is the
    /// engine's observation time, not Trunk's `stateChangedAt` — it is
    /// what "how long has this entry been sitting in this state?" needs
    /// and it stays on the same clock as every other engine timestamp.
    /// Only ever touches an `active` row, and never replaces
    /// [`TRUNK_INTENT_WITHDRAW`]: a poll that was in flight when the request
    /// ended must not lose the owed cancel. A review-fix hold is protected the
    /// same way: [`TRUNK_INTENT_HELD_FOR_REVIEW`] only advances to
    /// [`TRUNK_INTENT_HELD_CANCELLED`] or `withdraw`, and that in turn only to
    /// `withdraw`.
    pub fn record_trunk_merge_intent_state(&self, id: &str, state: &str) -> Result<bool> {
        let conn = self.connect()?;
        record_trunk_merge_intent_state_in_tx(&conn, id, state)
    }

    /// Forget that an eviction (`failed` / `pending_failure`) was observed
    /// for an intent, returning it to its pre-observation state.
    ///
    /// For an eviction the poller saw but could not act on yet: a recorded
    /// eviction is treated as already dealt with and never looked at again,
    /// so leaving it recorded would drop the remediation. Cleared, the next
    /// sweep resolves the entry afresh. Touches nothing but an `active` row
    /// still carrying the eviction, so a sentinel written meanwhile survives.
    pub fn forget_trunk_merge_intent_eviction(&self, id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE trunk_merge_intents
             SET last_trunk_state = NULL, last_trunk_state_at = NULL
             WHERE id = ?1
               AND status = 'active'
               AND last_trunk_state IN ('failed', 'pending_failure')",
            params![id],
        )?;
        Ok(changed > 0)
    }

    /// Record a Boss-driven resubmit: bump `submit_count` and clear
    /// `last_trunk_state`/`last_trunk_state_at` back to their pre-observation
    /// state, so the next `getQueue` probe treats the entry as freshly
    /// enqueued rather than still carrying the sentinel
    /// (`trunk_queue_poller::TRUNK_INTENT_AWAITING_RESUBMIT`) or terminal
    /// (`failed`/`pending_failure`) state that triggered the resubmit.
    /// Only ever touches an `active` row not marked
    /// [`TRUNK_INTENT_WITHDRAW`] — mirrors
    /// [`Self::record_trunk_merge_intent_state`]'s guard. `None` when nothing
    /// was recorded, which after a successful submit means the request ended
    /// meanwhile and the entry is still to be cancelled.
    pub fn record_trunk_merge_intent_resubmit(&self, id: &str) -> Result<Option<TrunkMergeIntent>> {
        let conn = self.connect()?;
        let rows = conn.execute(
            "UPDATE trunk_merge_intents
             SET submit_count = submit_count + 1, last_trunk_state = NULL, last_trunk_state_at = NULL
             WHERE id = ?1 AND status = 'active'
               AND (last_trunk_state IS NULL OR last_trunk_state NOT IN (?2, ?3, ?4))",
            params![
                id,
                TRUNK_INTENT_WITHDRAW,
                TRUNK_INTENT_HELD_FOR_REVIEW,
                TRUNK_INTENT_HELD_CANCELLED
            ],
        )?;
        if rows == 0 {
            return Ok(None);
        }
        query_trunk_merge_intent(&conn, id)
    }

    /// Retire an intent into a terminal `status` (`merged` | `cancelled` |
    /// `exhausted`), freeing the `(work_item_id) WHERE status = 'active'`
    /// dedup slot for a future merge click.
    ///
    /// Guarded on `status = 'active'` so two sweeps racing the same
    /// terminal observation retire it exactly once — the returned `bool`
    /// is that "I am the one who retired it" signal, which the caller uses
    /// to fire the Review snap-back and attention item at most once.
    ///
    /// Deliberately leaves `last_trunk_state` alone: the intent's status
    /// and the queue's own state are different facts (an intent can be
    /// retired because its task went terminal, with no Trunk observation
    /// at all). Callers with an observed state record it via
    /// [`WorkDb::record_trunk_merge_intent_state`] *before* retiring —
    /// that method is itself `status = 'active'`-guarded.
    pub fn retire_trunk_merge_intent(&self, id: &str, status: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let identity: Option<(String, String)> = tx
            .query_row(
                "SELECT work_item_id, pr_url FROM trunk_merge_intents WHERE id = ?1 AND status = 'active'",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let rows = tx.execute(
            "UPDATE trunk_merge_intents SET status = ?2 WHERE id = ?1 AND status = 'active'",
            params![id, status],
        )?;
        if rows > 0
            && let Some((work_item_id, pr_url)) = identity
        {
            if status == "merged" {
                crate::merge_intent::end_automatic_origin_in_tx(
                    &tx,
                    &work_item_id,
                    &pr_url,
                    &crate::merge_intent::MergeIntentEnd {
                        status: boss_protocol::MERGE_INTENT_MERGED,
                        reason: boss_protocol::MERGE_INTENT_REASON_MERGED,
                        detail: None,
                        decided_head_sha: None,
                    },
                )?;
            } else {
                crate::merge_intent::end_automatic_origin_in_tx(
                    &tx,
                    &work_item_id,
                    &pr_url,
                    &crate::merge_intent::MergeIntentEnd {
                        status: boss_protocol::MERGE_INTENT_INVALIDATED,
                        reason: boss_protocol::MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
                        detail: Some(
                            "Automatic merge ended: the Trunk queue episode ended. It must qualify again.".into(),
                        ),
                        decided_head_sha: None,
                    },
                )?;
            }
        }
        tx.commit()?;
        Ok(rows > 0)
    }

    /// Delete a `trunk_merge_intents` row outright — used when a Trunk
    /// `submitPullRequest` call fails right after the intent was recorded,
    /// so "no intent row survives" a failed submission (design §"The merge
    /// verb"). Idempotent: deleting an unknown id is a no-op.
    pub fn delete_trunk_merge_intent(&self, id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute("DELETE FROM trunk_merge_intents WHERE id = ?1", params![id])?;
        Ok(())
    }
}

fn query_trunk_merge_intent(conn: &Connection, id: &str) -> Result<Option<TrunkMergeIntent>> {
    let sql = format!("SELECT {TRUNK_MERGE_INTENT_COLUMNS} FROM trunk_merge_intents WHERE id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let row = stmt.query_row(params![id], map_trunk_merge_intent).optional()?;
    Ok(row)
}

fn query_active_trunk_merge_intent(conn: &Connection, work_item_id: &str) -> Result<Option<TrunkMergeIntent>> {
    let sql = format!(
        "SELECT {TRUNK_MERGE_INTENT_COLUMNS} FROM trunk_merge_intents \
         WHERE work_item_id = ?1 AND status = 'active'"
    );
    let mut stmt = conn.prepare(&sql)?;
    let row = stmt
        .query_row(params![work_item_id], map_trunk_merge_intent)
        .optional()?;
    Ok(row)
}

pub(crate) fn record_trunk_merge_intent_state_in_tx(conn: &Connection, id: &str, state: &str) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE trunk_merge_intents
         SET last_trunk_state = ?2, last_trunk_state_at = ?3
         WHERE id = ?1
           AND status = 'active'
           AND (last_trunk_state IS NULL OR (last_trunk_state <> ?2 AND last_trunk_state <> ?4))
           AND (last_trunk_state IS NOT ?5 OR ?2 IN (?4, ?6))
           AND (last_trunk_state IS NOT ?6 OR ?2 = ?4)",
        params![
            id,
            state,
            now_string(),
            TRUNK_INTENT_WITHDRAW,
            TRUNK_INTENT_HELD_FOR_REVIEW,
            TRUNK_INTENT_HELD_CANCELLED
        ],
    )?;
    Ok(changed > 0)
}

/// Stamp the active Trunk intent [`TRUNK_INTENT_WITHDRAW`] so the queue
/// poller calls `cancelPullRequest` and retires the row only after Trunk
/// confirms. A no-op when there is no active intent.
pub(crate) fn mark_active_trunk_intent_withdraw_in_tx(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let Some(intent) = query_active_trunk_merge_intent(conn, work_item_id)? else {
        return Ok(false);
    };
    record_trunk_merge_intent_state_in_tx(conn, &intent.id, TRUNK_INTENT_WITHDRAW)
}

pub(crate) fn mark_active_trunk_intent_awaiting_resubmit_in_tx(
    conn: &Connection,
    work_item_id: &str,
    allowed_from: &[&str],
) -> Result<bool> {
    let Some(intent) = query_active_trunk_merge_intent(conn, work_item_id)? else {
        return Ok(false);
    };
    let Some(from) = intent
        .last_trunk_state
        .as_deref()
        .filter(|state| allowed_from.contains(state))
    else {
        return Ok(false);
    };
    // A PR whose draft has not been published yet cannot be submitted: hand
    // the request back to the publication wait instead, so publication
    // advances it to a resubmit as it would have before the hold.
    let still_draft: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pr_draft_publications WHERE pr_url = ?1 AND published_at IS NULL)",
        params![intent.pr_url],
        |row| row.get(0),
    )?;
    let target = if still_draft {
        crate::draft_publication_watch::TRUNK_INTENT_AWAITING_PUBLICATION
    } else {
        TRUNK_INTENT_AWAITING_RESUBMIT
    };
    // Releasing a hold is the one way out of a confirmed-cancelled submission,
    // which `record_trunk_merge_intent_state_in_tx` refuses to overwrite.
    if from == TRUNK_INTENT_HELD_CANCELLED {
        let changed = conn.execute(
            "UPDATE trunk_merge_intents
             SET last_trunk_state = ?2, last_trunk_state_at = ?3
             WHERE id = ?1 AND status = 'active' AND last_trunk_state = ?4",
            params![intent.id, target, now_string(), from],
        )?;
        return Ok(changed > 0);
    }
    record_trunk_merge_intent_state_in_tx(conn, &intent.id, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_db() -> WorkDb {
        crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
    }

    fn input(work_item_id: &str) -> TrunkMergeIntentInsertInput {
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(work_item_id)
            .pr_url("https://github.com/brianduff/flunge/pull/978")
            .pr_number(978)
            .repo("brianduff/flunge")
            .target_branch("main")
            .build()
    }

    #[test]
    fn insert_creates_an_active_row() {
        let db = test_db();
        let intent = db
            .insert_trunk_merge_intent(input("task_1"))
            .expect("insert succeeds")
            .expect("first insert is not a duplicate");
        assert_eq!(intent.work_item_id, "task_1");
        assert_eq!(intent.status, "active");
        assert_eq!(intent.submit_count, 1);
        assert_eq!(intent.pr_number, 978);
        assert_eq!(intent.repo, "brianduff/flunge");
        assert_eq!(intent.target_branch, "main");
        assert!(intent.last_trunk_state.is_none());
    }

    #[test]
    fn second_insert_for_the_same_work_item_is_ignored_while_active() {
        let db = test_db();
        db.insert_trunk_merge_intent(input("task_1")).unwrap().unwrap();
        let second = db.insert_trunk_merge_intent(input("task_1")).unwrap();
        assert!(second.is_none(), "duplicate active intent must not insert a second row");
    }

    #[test]
    fn insert_for_a_different_work_item_is_unaffected_by_an_existing_active_intent() {
        let db = test_db();
        db.insert_trunk_merge_intent(input("task_1")).unwrap().unwrap();
        let other = db
            .insert_trunk_merge_intent(input("task_2"))
            .unwrap()
            .expect("a different work item is not blocked by task_1's active intent");
        assert_eq!(other.work_item_id, "task_2");
    }

    #[test]
    fn get_active_returns_none_when_no_intent_exists() {
        let db = test_db();
        assert!(db.get_active_trunk_merge_intent("task_1").unwrap().is_none());
    }

    #[test]
    fn get_active_finds_the_inserted_row() {
        let db = test_db();
        let inserted = db.insert_trunk_merge_intent(input("task_1")).unwrap().unwrap();
        let found = db.get_active_trunk_merge_intent("task_1").unwrap().unwrap();
        assert_eq!(found.id, inserted.id);
    }

    #[test]
    fn delete_removes_the_row_and_frees_the_work_item_for_a_fresh_intent() {
        let db = test_db();
        let intent = db.insert_trunk_merge_intent(input("task_1")).unwrap().unwrap();
        db.delete_trunk_merge_intent(&intent.id).unwrap();
        assert!(db.get_active_trunk_merge_intent("task_1").unwrap().is_none());
        // Freed: a fresh insert for the same work item now succeeds.
        let fresh = db.insert_trunk_merge_intent(input("task_1")).unwrap();
        assert!(fresh.is_some());
    }

    #[test]
    fn delete_of_an_unknown_id_is_a_no_op() {
        let db = test_db();
        db.delete_trunk_merge_intent("tmi_does_not_exist").unwrap();
    }

    // ── poller-facing reads/writes ────────────────────────────────────

    /// A real task row so `list_active_trunk_merge_intents`'s join to
    /// `tasks` (for `product_id` / `status`) has something to match.
    fn seed_task(db: &WorkDb, name: &str) -> (String, String) {
        let product = crate::test_support::create_test_product_named(db, &format!("Product-{name}"));
        let task = crate::test_support::create_test_chore_manual(db, product.id.clone(), name);
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        (product.id, task.id)
    }

    fn input_for(work_item_id: &str) -> TrunkMergeIntentInsertInput {
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(work_item_id)
            .pr_url("https://github.com/brianduff/flunge/pull/978")
            .pr_number(978)
            .repo("brianduff/flunge")
            .target_branch("main")
            .build()
    }

    #[test]
    fn list_active_joins_product_and_task_status() {
        let db = test_db();
        let (product_id, task_id) = seed_task(&db, "queued-task");
        db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();

        let listed = db.list_active_trunk_merge_intents().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].intent.work_item_id, task_id);
        assert_eq!(listed[0].intent.status, "active");
        assert_eq!(listed[0].product_id, product_id);
        assert_eq!(listed[0].task_status, "in_review");
    }

    #[test]
    fn list_active_excludes_retired_intents_and_tombstoned_tasks() {
        let db = test_db();
        let (_, retired_task) = seed_task(&db, "retired");
        let retired = db.insert_trunk_merge_intent(input_for(&retired_task)).unwrap().unwrap();
        db.retire_trunk_merge_intent(&retired.id, "cancelled").unwrap();

        let (_, deleted_task) = seed_task(&db, "deleted");
        db.insert_trunk_merge_intent(input_for(&deleted_task)).unwrap().unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET deleted_at = '1' WHERE id = ?1", params![deleted_task])
            .unwrap();

        assert!(db.list_active_trunk_merge_intents().unwrap().is_empty());
    }

    #[test]
    fn record_state_reports_only_real_transitions() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "state");
        let intent = db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();

        assert!(db.record_trunk_merge_intent_state(&intent.id, "pending").unwrap());
        // Same state again is not news — no write, no transition log.
        assert!(!db.record_trunk_merge_intent_state(&intent.id, "pending").unwrap());
        assert!(db.record_trunk_merge_intent_state(&intent.id, "testing").unwrap());

        let stored = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap();
        assert_eq!(stored.last_trunk_state.as_deref(), Some("testing"));
        assert!(stored.last_trunk_state_at.is_some());
    }

    #[test]
    fn forgetting_an_eviction_clears_only_a_recorded_eviction() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "forget-eviction");
        let intent = db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();

        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();
        assert!(db.forget_trunk_merge_intent_eviction(&intent.id).unwrap());
        let stored = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap();
        assert!(stored.last_trunk_state.is_none());
        assert!(stored.last_trunk_state_at.is_none());

        // A hand-over sentinel is not an eviction left unhandled: it stays.
        db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .unwrap();
        assert!(!db.forget_trunk_merge_intent_eviction(&intent.id).unwrap());
        let stored = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap();
        assert_eq!(
            stored.last_trunk_state.as_deref(),
            Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
        );
    }

    #[test]
    fn resubmit_bumps_submit_count_and_clears_the_sentinel() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "resubmit");
        let intent = db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();
        assert_eq!(intent.submit_count, 1);
        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

        let resubmitted = db
            .record_trunk_merge_intent_resubmit(&intent.id)
            .unwrap()
            .expect("active intent");
        assert_eq!(resubmitted.submit_count, 2);
        assert!(resubmitted.last_trunk_state.is_none());
        assert!(resubmitted.last_trunk_state_at.is_none());

        let stored = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap();
        assert_eq!(stored.submit_count, 2);
    }

    #[test]
    fn resubmit_ignores_an_already_retired_intent() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "resubmit-retired");
        let intent = db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();
        db.retire_trunk_merge_intent(&intent.id, "cancelled").unwrap();

        assert!(db.record_trunk_merge_intent_resubmit(&intent.id).unwrap().is_none());
    }

    #[test]
    fn record_state_ignores_an_already_retired_intent() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "retired-state");
        let intent = db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();
        db.retire_trunk_merge_intent(&intent.id, "cancelled").unwrap();

        assert!(!db.record_trunk_merge_intent_state(&intent.id, "testing").unwrap());
    }

    const ADOPTED_HEAD: &str = "a898daa34a0151810ec44b2d69722f5df21119dd";

    fn adopted_input(task_id: &str, completed_at: Option<&str>) -> TrunkMergeIntentInsertInput {
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(task_id.to_owned())
            .pr_url("https://github.com/brianduff/flunge/pull/1156")
            .pr_number(1156)
            .repo("brianduff/flunge")
            .target_branch("main")
            .adopted_at_head_sha(ADOPTED_HEAD)
            .maybe_adopted_at_check_completed_at(completed_at.map(str::to_owned))
            .build()
    }

    /// The adoption idempotency key survives the intent's own lifecycle:
    /// once an episode has been adopted, it stays adopted even after the row
    /// is retired. That is what stops the merge poller re-adopting the same
    /// still-failed head check every sweep.
    #[test]
    fn adopted_episode_is_recorded_and_outlives_the_intents_status() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "adopted");
        const COMPLETED: &str = "2026-07-28T09:14:02Z";

        assert!(
            !db.trunk_merge_intent_adopted_at_episode(&task_id, ADOPTED_HEAD, Some(COMPLETED))
                .unwrap()
        );
        let intent = db
            .insert_trunk_merge_intent(adopted_input(&task_id, Some(COMPLETED)))
            .unwrap()
            .unwrap();
        assert_eq!(intent.adopted_at_head_sha.as_deref(), Some(ADOPTED_HEAD));
        assert_eq!(intent.adopted_at_check_completed_at.as_deref(), Some(COMPLETED));
        assert!(
            db.trunk_merge_intent_adopted_at_episode(&task_id, ADOPTED_HEAD, Some(COMPLETED))
                .unwrap()
        );

        db.retire_trunk_merge_intent(&intent.id, "cancelled").unwrap();
        assert!(
            db.trunk_merge_intent_adopted_at_episode(&task_id, ADOPTED_HEAD, Some(COMPLETED))
                .unwrap(),
            "a retired adoption still counts — otherwise the episode is re-adopted forever",
        );
        // A different head is a different episode, and a different work item
        // sharing a head sha is somebody else's episode.
        assert!(
            !db.trunk_merge_intent_adopted_at_episode(&task_id, "c6ce7e3a", Some(COMPLETED))
                .unwrap()
        );
        assert!(
            !db.trunk_merge_intent_adopted_at_episode("task_other", ADOPTED_HEAD, Some(COMPLETED))
                .unwrap()
        );
    }

    /// The half of the key that a head sha alone cannot express: a second
    /// queue episode on an *unchanged* head (cancel-then-requeue, or the
    /// requeue the base-mismatch attention item asks for) concludes a new
    /// check run, so it is a new key and must be adoptable.
    #[test]
    fn a_second_episode_on_the_same_head_is_a_distinct_adoption_key() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "requeued");

        let first = db
            .insert_trunk_merge_intent(adopted_input(&task_id, Some("2026-07-28T09:14:02Z")))
            .unwrap()
            .unwrap();
        db.retire_trunk_merge_intent(&first.id, "cancelled").unwrap();

        assert!(
            !db.trunk_merge_intent_adopted_at_episode(&task_id, ADOPTED_HEAD, Some("2026-07-28T11:40:55Z"))
                .unwrap(),
            "a later check run on the same head is a different episode and must still be adoptable",
        );
        assert!(
            db.insert_trunk_merge_intent(adopted_input(&task_id, Some("2026-07-28T11:40:55Z")))
                .unwrap()
                .is_some(),
        );
    }

    /// A leaf that reported no `completedAt` still adopts exactly once: the
    /// existence probe matches NULL with `IS`, not `=`, so the stored NULL
    /// compares equal to the absent value rather than to nothing.
    #[test]
    fn a_missing_completed_at_still_matches_its_own_adoption() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "no-completed-at");

        db.insert_trunk_merge_intent(adopted_input(&task_id, None))
            .unwrap()
            .unwrap();
        assert!(
            db.trunk_merge_intent_adopted_at_episode(&task_id, ADOPTED_HEAD, None)
                .unwrap(),
            "without NULL-safe matching this episode would be re-adopted every sweep",
        );
    }

    /// A merge-verb intent leaves both columns NULL, which is what makes
    /// them usable as the "who started this episode?" provenance marker.
    #[test]
    fn merge_verb_intents_are_not_marked_adopted() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "merge-verb");
        let intent = db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();
        assert!(intent.adopted_at_head_sha.is_none());
        assert!(intent.adopted_at_check_completed_at.is_none());
        assert!(
            !db.trunk_merge_intent_adopted_at_episode(&task_id, "any-sha", None)
                .unwrap(),
            "a NULL adopted_at_head_sha must never match an existence probe",
        );
    }

    #[test]
    fn retire_is_single_shot_and_frees_the_work_item() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "retire");
        let intent = db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, "cancelled").unwrap();

        assert!(db.retire_trunk_merge_intent(&intent.id, "cancelled").unwrap());
        // A second sweep observing the same terminal state must not
        // re-fire the snap-back / attention item.
        assert!(!db.retire_trunk_merge_intent(&intent.id, "cancelled").unwrap());

        assert!(db.get_active_trunk_merge_intent(&task_id).unwrap().is_none());
        // Retiring preserves the last observed Trunk state rather than
        // overwriting it with the intent's own status vocabulary.
        let row: (String, Option<String>) = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT status, last_trunk_state FROM trunk_merge_intents WHERE id = ?1",
                params![intent.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("cancelled".to_owned(), Some("cancelled".to_owned())));
        // The dedup slot is free: a fresh merge click can enqueue again.
        assert!(db.insert_trunk_merge_intent(input_for(&task_id)).unwrap().is_some());
    }

    #[test]
    fn insert_can_atomically_set_initial_trunk_state() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "initial-state");
        let intent = db
            .insert_trunk_merge_intent(
                TrunkMergeIntentInsertInput::builder()
                    .work_item_id(task_id)
                    .pr_url("https://github.com/brianduff/flunge/pull/978")
                    .pr_number(978)
                    .repo("brianduff/flunge")
                    .target_branch("main")
                    .initial_trunk_state(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
                    .build(),
            )
            .unwrap()
            .expect("inserted");
        assert_eq!(
            intent.last_trunk_state.as_deref(),
            Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
        );
        assert!(intent.last_trunk_state_at.is_some());
    }

    /// Releasing a hold on a PR whose draft is still unpublished goes back to
    /// waiting for publication, never to a resubmit the queue would refuse;
    /// once published, release resubmits.
    #[test]
    fn releasing_a_hold_on_an_unpublished_draft_waits_for_publication() {
        let db = test_db();
        let (_, task_id) = seed_task(&db, "held-draft");
        let pr_url = "https://github.com/brianduff/flunge/pull/978";
        db.record_draft_pr_created(pr_url, &task_id, false).unwrap();
        db.insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(task_id.clone())
                .pr_url(pr_url)
                .pr_number(978)
                .repo("brianduff/flunge")
                .target_branch("main")
                .initial_trunk_state(TRUNK_INTENT_HELD_CANCELLED)
                .build(),
        )
        .unwrap()
        .expect("inserted");

        assert!(
            db.mark_active_trunk_intent_awaiting_resubmit(&task_id, &[TRUNK_INTENT_HELD_CANCELLED])
                .unwrap()
        );
        let state = |db: &WorkDb| {
            db.get_active_trunk_merge_intent(&task_id)
                .unwrap()
                .unwrap()
                .last_trunk_state
        };
        assert_eq!(
            state(&db).as_deref(),
            Some(crate::draft_publication_watch::TRUNK_INTENT_AWAITING_PUBLICATION)
        );

        db.record_draft_pr_published(pr_url, None, "test").unwrap();
        assert_eq!(state(&db).as_deref(), Some(TRUNK_INTENT_AWAITING_RESUBMIT));
    }
}
