use super::*;
use crate::ci_remediation_insert::{CiRemediationInsertKind, insert_ci_remediation_row};

/// Raw row read by [`WorkDb::ci_budget_snapshot`]:
/// `(per_pr_override, product_default, attempts_used, status, blocked_reason)`.
type CiBudgetRow = (Option<i64>, i64, i64, Option<String>, Option<String>);

/// Unstamped granted rows older than this are retired as `grant_interrupted`.
pub const GRANT_CI_FIX_GATHER_BUDGET_SECS: i64 = 45;

/// The head a fix's revision pushed, read from the revision's own executions
/// (`work_executions.pr_head_after`, the commit GitHub confirmed for that
/// revision run), when the attempt's `head_sha_after` is still unset.
///
/// When retirement runs before the revision finishes, `pr_head_after` is not
/// yet written and `record_worker_pr_completion` later copies the confirmed
/// commit onto the ended attempt (`copy_revision_produced_commit_onto_ended_attempts`).
/// `None` when the attempt has no revision, the revision pushed nothing, or
/// the head is already recorded.
pub(crate) fn revision_pushed_head_for_attempt(
    conn: &Connection,
    table: &str,
    attempt_id: &str,
) -> Result<Option<String>> {
    debug_assert!(matches!(table, "ci_remediations" | "conflict_resolutions"));
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            &format!("SELECT revision_task_id, head_sha_after FROM {table} WHERE id = ?1"),
            [attempt_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((Some(revision), after)) = row else {
        return Ok(None);
    };
    if after.as_deref().is_some_and(|head| !head.is_empty()) {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT pr_head_after FROM work_executions
              WHERE work_item_id = ?1 AND NULLIF(pr_head_after, '') IS NOT NULL
              ORDER BY finished_at IS NULL, CAST(finished_at AS INTEGER) DESC, id DESC LIMIT 1",
            [&revision],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn mark_ci_remediation_succeeded_in_tx(
    conn: &Connection,
    attempt_id: &str,
    head_sha_after: Option<&str>,
) -> Result<Option<CiRemediation>> {
    let now = now_string();
    let pushed = match head_sha_after {
        Some(_) => None,
        None => revision_pushed_head_for_attempt(conn, "ci_remediations", attempt_id)?,
    };
    let head_sha_after = head_sha_after.or(pushed.as_deref());
    let rows = conn.execute(
        "UPDATE ci_remediations
            SET status         = 'succeeded',
                head_sha_after = COALESCE(?2, head_sha_after),
                finished_at    = COALESCE(finished_at, ?3)
          WHERE id = ?1
            AND status IN ('pending', 'running')",
        params![attempt_id, head_sha_after, now],
    )?;
    if rows == 0 {
        return Ok(None);
    }
    query_ci_remediation(conn, attempt_id)
}

/// Record a `ci_remediations` attempt leaving the active set as `abandoned`.
///
/// Called by every writer that sets `status = 'abandoned'` (the two below and
/// the verified-requeue delivery in `queue_ci_evidence`), so the engine log
/// alone answers "when and why did this attempt retire?". It matters most for
/// an attempt with a linked revision: once the attempt is terminal the
/// revision reconciler stops dispatching that revision, and without this line
/// the log shows the revision settling with no record of what retired the
/// attempt underneath it.
pub(crate) fn log_ci_remediation_abandoned(attempt: &CiRemediation, reason: &str) {
    tracing::info!(
        attempt_id = %attempt.id,
        work_item_id = %attempt.work_item_id,
        pr_url = %attempt.pr_url,
        reason,
        revision_task_id = attempt.revision_task_id.as_deref().unwrap_or(""),
        failure_kind = attempt.failure_kind.as_deref().unwrap_or(""),
        "ci_remediations: attempt abandoned",
    );
}

fn abandon_stale_unstamped_granted_in_tx(conn: &Connection, work_item_id: Option<&str>) -> Result<usize> {
    let now = now_string();
    Ok(conn.execute(
        "UPDATE ci_remediations
            SET status         = 'abandoned',
                failure_reason = 'grant_interrupted',
                finished_at    = COALESCE(finished_at, ?2)
          WHERE human_granted = 1
            AND revision_task_id IS NULL
            AND status IN ('pending', 'running')
            AND CAST(created_at AS INTEGER) <= CAST(?2 AS INTEGER) - ?3
            AND (?1 IS NULL OR work_item_id = ?1)",
        params![work_item_id, now, GRANT_CI_FIX_GATHER_BUDGET_SECS],
    )?)
}

pub(crate) fn abandon_active_ci_remediations_for_work_item_in_tx(
    conn: &Connection,
    work_item_id: &str,
    reason: &str,
    include_queue_side: bool,
) -> Result<Vec<CiRemediation>> {
    let now = now_string();
    let queue_side_filter = if include_queue_side {
        ""
    } else {
        " AND (failure_kind IS NULL OR failure_kind NOT IN ('trunk_queue_eviction', 'merge_queue_rebounce'))"
    };
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM ci_remediations
              WHERE work_item_id = ?1
                AND status IN ('pending', 'running')
                {queue_side_filter}
              ORDER BY created_at ASC, id ASC",
        ))?;
        let rows = stmt.query_map([work_item_id], |row| row.get(0))?;
        collect_rows(rows)?
    };
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    conn.execute(
        &format!(
            "UPDATE ci_remediations
                SET status         = 'abandoned',
                    failure_reason = ?2,
                    finished_at    = COALESCE(finished_at, ?3)
              WHERE work_item_id = ?1
                AND status IN ('pending', 'running')
                {queue_side_filter}",
        ),
        params![work_item_id, reason, now],
    )?;
    let mut abandoned = Vec::with_capacity(ids.len());
    for id in &ids {
        if let Some(row) = query_ci_remediation(conn, id)? {
            log_ci_remediation_abandoned(&row, reason);
            abandoned.push(row);
        }
    }
    Ok(abandoned)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Chores and project_tasks the engine previously flagged with
    /// `blocked: merge_conflict`. The merge poller iterates this list
    /// alongside [`Self::list_chores_pending_merge_check`] so that a
    /// PR returning to a mergeable state can be detected and the
    /// parent flipped back to `in_review` (design Q1's probe-pool
    /// extension).
    ///
    /// Same `PendingMergeCheck` shape as the in-review list so the
    /// poller can chain both iterators through one sweep loop.
    pub fn list_chores_blocked_on_merge_conflict(&self) -> Result<Vec<PendingMergeCheck>> {
        self.query_pending_merge_checks("t.status = 'blocked' AND t.blocked_reason = 'merge_conflict'")
    }

    /// CI-remediation attempts that are stranded: the parent task is
    /// `blocked: ci_failure`, the `ci_remediations` row is `pending`,
    /// and no live execution (`kind='ci_remediation'` AND
    /// `status IN ('ready','claimed','running','waiting_human')`) exists for that
    /// `work_item_id`. This occurs when two merge-queue dequeue events
    /// land in the same sweep: the first flips the task (consuming the
    /// `status='in_review'` WHERE guard on `mark_chore_blocked_ci_failure`)
    /// and the second inserts a new `ci_remediations` row but cannot flip
    /// the task again, leaving the row without an executor. The merge
    /// poller's recovery sweep re-emits a fresh execution request for
    /// each stranded row so a worker is dispatched.
    ///
    /// `ci_failure_exhausted` rows are excluded — the budget is spent and
    /// those tasks must not be automatically re-dispatched.
    ///
    /// Post-cutover (Phase 4): rows with `revision_task_id` set are owned by
    /// the revision substrate — the `fix`-kind CI producer now delivers via
    /// an engine-triggered `revision_implementation`, not a bespoke
    /// `ci_remediation` execution. Excluding them keeps this rescue path from
    /// resurrecting the dormant dispatch for a row that already has a revision
    /// fix-vehicle; only legacy / `retrigger` / `merge_queue_rebounce` pending
    /// rows (all `revision_task_id IS NULL`) are recovered.
    pub fn list_stranded_ci_remediation_attempts(&self) -> Result<Vec<StrandedCiRemediationAttempt>> {
        let conn = self.connect()?;
        // Re-emitting an execution for a stranded attempt is upkeep, so a
        // parked parent's attempt stays stranded until the row is un-parked.
        let upkeep = super::parking::upkeep_eligible_task_sql("t");
        let mut stmt = conn.prepare(&format!(
            "SELECT cr.id, cr.work_item_id, cr.product_id, cr.pr_url
             FROM ci_remediations cr
             WHERE cr.status = 'pending'
               AND cr.revision_task_id IS NULL
               AND EXISTS (
                   SELECT 1 FROM tasks t
                   WHERE t.id = cr.work_item_id
                     AND t.status = 'blocked'
                     AND t.blocked_reason = 'ci_failure'
                     AND t.deleted_at IS NULL
                     AND {upkeep}
               )
               AND NOT EXISTS (
                   SELECT 1 FROM work_executions we
                   WHERE we.work_item_id = cr.work_item_id
                     AND we.kind = 'ci_remediation'
                     AND we.status IN ('ready', 'claimed', 'running', 'waiting_human')
               )
             ORDER BY cr.created_at ASC",
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok(StrandedCiRemediationAttempt {
                attempt_id: row.get(0)?,
                work_item_id: row.get(1)?,
                product_id: row.get(2)?,
                pr_url: row.get(3)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Chores and project_tasks the engine has flagged with either
    /// `blocked: ci_failure` or `blocked: ci_failure_exhausted`. The
    /// merge poller iterates this list alongside the in_review and
    /// merge-conflict-blocked lists so that:
    ///   - a still-`ci_failure` row can be observed for the symmetric
    ///     "CI went green again" transition, and
    ///   - a `ci_failure_exhausted` row is *also* probed, because the
    ///     user (or the provider) can clear the failure out from under
    ///     the engine and we want the parent to snap back to
    ///     `in_review` without manual intervention. Re-probing an
    ///     exhausted row does *not* re-fire the auto-fix flow (the
    ///     engine has given up); it only watches for the clear signal
    ///     (design §Q1 "Probe-pool extension").
    pub fn list_chores_blocked_on_ci_failure(&self) -> Result<Vec<PendingMergeCheck>> {
        self.query_pending_merge_checks(
            "t.status = 'blocked' AND t.blocked_reason IN ('ci_failure', 'ci_failure_exhausted')",
        )
    }

    /// Blocked chores/project_tasks with a bound PR whose scalar reason is
    /// `dependency` or `review_feedback`. Those reasons carry no own
    /// candidate list, so a parent parked there is otherwise invisible to
    /// every sweep pass, and a CONFLICTING or red-CI PR sitting behind one
    /// is never probed. The sweep de-dupes by work_item_id, so overlap with
    /// the reason-keyed lists (which this predicate excludes) is harmless.
    ///
    /// Deliberately an explicit IN-list rather than a NOT-IN one: a blocked
    /// row can carry `deletion_signoff` (a human-facing sign-off gate, not a
    /// remediable state) or any free-form label a human sets, and admitting
    /// those here would let `sweep_one` mint CI-fix/queue-rejection
    /// revisions, or retire/complete the row, for a reason this list was
    /// never meant to reach. Widening this set is an opt-in decision, not
    /// something a new reason should fall into silently.
    pub fn list_chores_blocked_other_with_pr(&self) -> Result<Vec<PendingMergeCheck>> {
        self.query_pending_merge_checks(
            "t.status = 'blocked'
               AND t.pr_url IS NOT NULL
               AND t.pr_url != ''
               AND t.blocked_reason IN ('dependency', 'review_feedback')",
        )
    }

    /// Parents that have stranded in `status='blocked'` with a NULL scalar
    /// `blocked_reason` **and** an empty active `task_blocked_signals` set,
    /// yet are owned by the remediation substrate (a `conflict_resolutions`
    /// or `ci_remediations` attempt spawned a `revision_task_id` for them)
    /// and still carry a bound PR.
    ///
    /// These rows are invisible to every other merge-poller candidate list:
    /// [`Self::list_chores_pending_merge_check`] only returns `in_review`
    /// rows, and [`Self::list_chores_blocked_on_merge_conflict`] /
    /// [`Self::list_chores_blocked_on_ci_failure`] key on the scalar
    /// `blocked_reason`, which is NULL here. So a PR that is still
    /// dirty/red is never re-probed, no `task_blocked_signals` row is
    /// re-armed, and no remediation revision ever (re)spawns — the parent
    /// rests `blocked` forever with no affordance to recover (the PR #1077
    /// strand). The merge poller's stranded-blocked reconciliation
    /// pass re-probes these and re-canonicalises a still-dirty row back
    /// into the standard `blocked: merge_conflict` / `blocked: ci_failure`
    /// loop via [`Self::recanonicalize_blocked_merge_conflict`] /
    /// [`Self::recanonicalize_blocked_ci_failure`].
    ///
    /// Rows owned by *other* subsystems are deliberately excluded:
    /// `blocked: dependency` / `blocked: parent_pr_closed` carry a non-NULL
    /// scalar reason (so the `blocked_reason IS NULL` guard skips them), and
    /// a *pure* dependency block carries no remediation attempt (so the
    /// `revision_task_id IS NOT NULL` EXISTS guard screens it out). The
    /// caller additionally skips any row still gated by an unsatisfied
    /// prerequisite, leaving genuine dependency blocks to the
    /// dependency-unblock sweep.
    pub fn list_chores_stranded_blocked_remediation(&self) -> Result<Vec<PendingMergeCheck>> {
        // Re-arming a stranded signal and spawning a fresh remediation revision
        // is upkeep, so a parked parent is not reconciled here; unlike the
        // merge poller's main lists this one carries no terminal-fact
        // observation of its own, so the exclusion belongs in the listing.
        let upkeep = super::parking::upkeep_eligible_task_sql("t");
        self.query_pending_merge_checks(&format!(
            "t.status = 'blocked'
               AND {upkeep}
               AND t.blocked_reason IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM task_blocked_signals s
                    WHERE s.work_item_id = t.id
                      AND s.cleared_at IS NULL
               )
               AND (
                   EXISTS (
                       SELECT 1 FROM conflict_resolutions cr
                        WHERE cr.work_item_id = t.id
                          AND cr.revision_task_id IS NOT NULL
                   )
                   OR EXISTS (
                       SELECT 1 FROM ci_remediations ci
                        WHERE ci.work_item_id = t.id
                          AND ci.revision_task_id IS NOT NULL
                   )
               )",
        ))
    }

    /// Re-canonicalise a stranded NULL-reason blocked parent (see
    /// [`Self::list_chores_stranded_blocked_remediation`]) back into the
    /// standard `blocked: merge_conflict` state and re-arm its
    /// `task_blocked_signals` row, so the merge poller's normal
    /// blocked-on-merge_conflict probe re-discovers it and the conflict
    /// detection path spawns a fresh remediation revision.
    ///
    /// The WHERE guard requires `status='blocked' AND blocked_reason IS
    /// NULL` so this can only re-claim a genuinely-orphaned row — it never
    /// overwrites a `dependency`, `merge_conflict`, or `ci_failure` reason
    /// a live owner set. `status` itself is left at `blocked`; only the
    /// scalar reason is filled in and the signal armed. Returns the updated
    /// task on the flip; `Ok(None)` on a WHERE-guard miss (the row was
    /// moved or cleared concurrently).
    pub fn recanonicalize_blocked_merge_conflict(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        self.recanonicalize_blocked_signal(work_item_id, pr_url, "merge_conflict")
    }

    /// CI analogue of [`Self::recanonicalize_blocked_merge_conflict`]:
    /// re-claim a stranded NULL-reason blocked parent as
    /// `blocked: ci_failure` and re-arm the matching `task_blocked_signals`
    /// row so the merge poller re-discovers it and the CI detection path
    /// spawns a fresh remediation revision.
    pub fn recanonicalize_blocked_ci_failure(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        self.recanonicalize_blocked_signal(work_item_id, pr_url, "ci_failure")
    }

    fn recanonicalize_blocked_signal(&self, work_item_id: &str, pr_url: &str, reason: &str) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = crate::task_status_audit::execute(
            &tx,
            "recanonicalize_blocked_signal",
            "engine",
            "UPDATE tasks
                SET blocked_reason    = ?3,
                    last_status_actor = 'engine',
                    updated_at        = ?4
              WHERE id = ?1
                AND status = 'blocked'
                AND blocked_reason IS NULL
                AND pr_url = ?2
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, reason, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        upsert_task_blocked_signal(&tx, work_item_id, reason, None, &now)?;
        let updated = query_task(&tx, work_item_id)?
            .with_context(|| format!("unknown task after {reason} re-canonicalisation: {work_item_id}"))?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Foreign-bucket takeover (PR #1861): re-bucket a chore/
    /// project_task currently `blocked: ci_failure` or
    /// `blocked: ci_failure_exhausted` into `blocked: merge_conflict`.
    ///
    /// Unlike [`Self::recanonicalize_blocked_merge_conflict`] (which only
    /// claims a NULL-reason strand), this explicitly overwrites *another*
    /// watcher's scalar reason. It exists because a row `ci_watch` flips and
    /// then fails to return to `in_review` (e.g. a merge-queue rebounce gap)
    /// is invisible to every reason-scoped candidate
    /// list `conflict_watch` would otherwise use — `mark_chore_blocked_merge_conflict`'s
    /// `status='in_review'` WHERE guard never matches it, so without an
    /// explicit takeover a live CONFLICTING probe is silently dropped forever.
    ///
    /// Callers are responsible for superseding any active `ci_remediations`
    /// attempt first (conflict pre-empts CI per design §Q1) — this method
    /// only owns the `tasks` / `task_blocked_signals` transition. The WHERE
    /// guard requires the CURRENT reason to still be `ci_failure` or
    /// `ci_failure_exhausted` so a concurrent clear/human move is respected.
    /// Returns the updated task on the flip; `Ok(None)` on a WHERE-guard
    /// miss.
    pub fn retarget_blocked_ci_failure_to_merge_conflict(
        &self,
        work_item_id: &str,
        pr_url: &str,
    ) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = crate::task_status_audit::execute(
            &tx,
            "retarget_blocked_ci_failure_to_merge_conflict",
            "engine",
            "UPDATE tasks
                SET blocked_reason     = 'merge_conflict',
                    blocked_detail     = NULL,
                    blocked_attempt_id = NULL,
                    last_status_actor  = 'engine',
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'blocked'
                AND blocked_reason IN ('ci_failure', 'ci_failure_exhausted')
                AND pr_url = ?2
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        tx.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason IN ('ci_failure', 'ci_failure_exhausted', 'ci_flaky_retriggered')
                AND cleared_at IS NULL",
            params![work_item_id, now],
        )?;
        upsert_task_blocked_signal(&tx, work_item_id, "merge_conflict", None, &now)?;
        let updated = query_task(&tx, work_item_id)?
            .with_context(|| format!("unknown task after ci_failure->merge_conflict retarget: {work_item_id}"))?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// WHERE-guarded flip of a chore/project_task from `in_review`
    /// to `blocked: merge_conflict`. Idempotent — a second call for
    /// a row already in this state updates zero rows and returns
    /// `Ok(None)`. Returns the updated task on the transition.
    ///
    /// The guard `status = 'in_review' AND pr_url = ?pr_url` is
    /// load-bearing: it prevents the engine from clobbering a row a
    /// human just moved elsewhere (e.g. manually back to `active`)
    /// or a PR that has been re-pointed at a different URL.
    pub fn mark_chore_blocked_merge_conflict(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = crate::task_status_audit::execute(
            &tx,
            "mark_chore_blocked_merge_conflict",
            "engine",
            "UPDATE tasks
                SET status            = 'blocked',
                    blocked_reason    = 'merge_conflict',
                    last_status_actor = 'engine',
                    updated_at        = ?3
              WHERE id = ?1
                AND status = 'in_review'
                AND pr_url = ?2
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        // A conflict encountered during an accepted merge remains part of
        // that merge until resolution fails or requires a revision.
        let merging: bool = tx.query_row(
            "SELECT merge_queue_state IS NOT NULL AND COALESCE((SELECT merge_mechanism FROM products WHERE id = tasks.product_id), 'direct') = 'direct' FROM tasks WHERE id = ?1",
            [work_item_id], |row| row.get(0),
        )?;
        if merging {
            let base: Option<String> = tx.query_row(
                "SELECT base_branch FROM conflict_resolutions WHERE work_item_id = ?1 ORDER BY created_at DESC LIMIT 1",
                [work_item_id], |row| row.get(0),
            ).optional()?;
            crate::merge_conflict_merging::start(
                &tx,
                work_item_id,
                pr_url,
                base.as_deref().filter(|s| !s.is_empty()).unwrap_or("main"),
            )?;
        }
        // Phase 10 #31: keep the multi-signal side table in sync with
        // the scalar flip. `attempt_id` is `None` here because
        // `insert_conflict_resolution` runs immediately after this
        // method (it stamps `tasks.blocked_attempt_id`); the side
        // table's `attempt_id` is filled lazily by the attempt-insert
        // path below. The polymorphic clear dispatch only needs the
        // `reason` row to be present, so this stays correct even
        // before the attempt id lands.
        upsert_task_blocked_signal(&tx, work_item_id, "merge_conflict", None, &now)?;
        let updated = query_task(&tx, work_item_id)?
            .with_context(|| format!("unknown task after merge_conflict flip: {work_item_id}"))?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Result-gate halt: flip a chore/project_task currently
    /// `blocked: merge_conflict` to `blocked: deletion_signoff` when the
    /// escalation ladder's mechanical rungs (0/1) push a resolution the
    /// both-parents deletion tripwire rejects. Mirrors
    /// the `blocked_reason` the worker-driven `pr_review` path stamps via
    /// `record_worker_pr_completion`'s
    /// `WorkerPrCompletionTarget::BlockedDeletionSignoff` (`work/pr_flow.rs`),
    /// so a deletion halts identically regardless of which rung produced
    /// it. Requires the task to still be in the `blocked: merge_conflict`
    /// state the caller flipped it into up front — a WHERE guard, so a
    /// row a human already moved is left alone. Idempotent: `Ok(None)`
    /// when the guard misses.
    pub fn mark_chore_blocked_deletion_signoff(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        self.halt_deletion_signoff(work_item_id, pr_url, None)
    }

    /// Retire the attempt, persist the deletion list, and stop the standing
    /// merge in the same transaction. Also repairs an older succeeded attempt
    /// with a still-blocked parent.
    pub fn halt_conflict_resolution_for_deletion_signoff(
        &self,
        attempt_id: &str,
        rung: i64,
        deletions: &[String],
    ) -> Result<Option<Task>> {
        self.halt_conflict_resolution_for_deletion_signoff_with_reclassify(attempt_id, rung, deletions, false)
    }

    /// Like [`Self::halt_conflict_resolution_for_deletion_signoff`], and when
    /// `attempt_id` is a `ci_merge_rebase` attempt, atomically takes over a
    /// `blocked: ci_failure` / `ci_failure_exhausted` card into
    /// `blocked: deletion_signoff` (clearing CI-failure blocked signals) in the
    /// same transaction. When `reclassify_ci_merge_rebase` is true (rung 0
    /// resolved real conflicted files), also reclassifies the attempt to
    /// `review_watch` in that same transaction and replays its withheld ladder
    /// outcome counters once on commit.
    pub fn halt_conflict_resolution_for_deletion_signoff_with_reclassify(
        &self,
        attempt_id: &str,
        rung: i64,
        deletions: &[String],
        reclassify_ci_merge_rebase: bool,
    ) -> Result<Option<Task>> {
        let attempt = self
            .get_conflict_resolution(attempt_id)?
            .with_context(|| format!("unknown conflict attempt: {attempt_id}"))?;
        let is_ci_merge_rebase = attempt.event_source == crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let reclassified = if is_ci_merge_rebase && reclassify_ci_merge_rebase {
            tx.execute(
                "UPDATE conflict_resolutions
                    SET event_source = 'review_watch'
                  WHERE id = ?1 AND event_source = ?2",
                params![attempt_id, crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE],
            )? > 0
        } else {
            false
        };
        let tier = if rung == 0 { "deterministic" } else { "engine_rebase" };
        let reason = format!("deletion tripwire: {}", deletions.join("; "));
        crate::conflict_ladder_telemetry::append_ladder_outcome_in_tx(
            &tx,
            attempt_id,
            tier,
            "halted_for_signoff",
            &reason,
            deletions,
        )?;
        crate::conflict_res::mark_conflict_resolution_succeeded_at_rung_in_tx(&tx, attempt_id, None, rung)?;
        let updated = mark_deletion_signoff_with_takeover_in_tx(
            &tx,
            &attempt.work_item_id,
            &attempt.pr_url,
            Some(deletions),
            Some(attempt_id),
            is_ci_merge_rebase,
        )?;
        tx.commit()?;
        drop(conn);
        // A clean CI-merge rebase is not a conflict-ladder decision; when
        // rung 0 actually resolved conflicts (`reclassified`), replay every
        // recorded outcome (including `halted_for_signoff`) into the counters
        // once.
        if reclassified {
            self.replay_ladder_outcome_counters(attempt_id)?;
        } else if !is_ci_merge_rebase {
            self.count_ladder_outcome(tier, "halted_for_signoff");
        }
        Ok(updated)
    }

    fn halt_deletion_signoff(
        &self,
        work_item_id: &str,
        pr_url: &str,
        attempt: Option<(&str, i64)>,
    ) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some((id, rung)) = attempt {
            crate::conflict_res::mark_conflict_resolution_succeeded_at_rung_in_tx(&tx, id, None, rung)?;
        }
        let updated = mark_deletion_signoff_in_tx(&tx, work_item_id, pr_url, None, attempt.map(|(id, _)| id))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Symmetric retire path: flip a chore/project_task currently
    /// `blocked: merge_conflict` back to `in_review` and clear the
    /// reason / attempt-id columns. Idempotent. Returns the updated
    /// task on the transition; `Ok(None)` when the WHERE clause
    /// missed (row already cleared, manually moved, or its PR url
    /// changed underneath us).
    pub fn clear_chore_blocked_merge_conflict(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let cleared = clear_blocked_merge_conflict_in_tx(&tx, work_item_id, pr_url, "engine")?;
        tx.commit()?;
        Ok(cleared)
    }

    /// Stricter variant of [`Self::clear_chore_blocked_merge_conflict`]
    /// that also requires `blocked_attempt_id = ?attempt_id` in the
    /// WHERE clause (design Q5). Used by the auto-retire path when an
    /// engine-managed `conflict_resolutions` row exists for the
    /// transition: the attempt-id guard guarantees we only undo *our
    /// own* blocked rows, even if a human concurrently re-flipped the
    /// chore to a fresh `blocked: merge_conflict` under a different
    /// attempt id. Idempotent; returns `Ok(None)` on WHERE-guard miss.
    pub fn clear_chore_blocked_merge_conflict_for_attempt(
        &self,
        work_item_id: &str,
        pr_url: &str,
        attempt_id: &str,
    ) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = crate::task_status_audit::execute(
            &tx,
            "clear_chore_blocked_merge_conflict_for_attempt",
            "engine",
            "UPDATE tasks
                SET status             = 'in_review',
                    blocked_reason     = NULL,
                    blocked_detail     = NULL,
                    blocked_attempt_id = NULL,
                    last_status_actor  = 'engine',
                    updated_at         = ?4
              WHERE id = ?1
                AND status = 'blocked'
                AND blocked_reason = 'merge_conflict'
                AND pr_url = ?2
                AND blocked_attempt_id = ?3
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, attempt_id, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        crate::merge_conflict_merging::clear_stopped(&tx, work_item_id)?;
        // Phase 10 #31: keep the side table in sync (see the relaxed
        // sibling [`Self::clear_chore_blocked_merge_conflict`]).
        tx.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason = 'merge_conflict'
                AND cleared_at IS NULL",
            params![work_item_id, now],
        )?;
        let updated = query_task(&tx, work_item_id)?
            .with_context(|| format!("unknown task after merge_conflict clear: {work_item_id}"))?;
        super::dispatch_helpers::resolve_attention_kind_in_tx(
            &tx,
            work_item_id,
            crate::LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND,
        )?;
        super::dispatch_helpers::resolve_attention_kind_in_tx(
            &tx,
            work_item_id,
            CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
        )?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Upsert the `merge_conflict` signal into `task_blocked_signals`
    /// without changing the parent task's `status` column. Called when
    /// an engine-triggered conflict-resolution revision is in flight and
    /// the parent should stay `in_review` (post-revision-unification
    /// parent-state model, §Q2 reconciliation).
    ///
    /// The active signal ensures `maybe_clear_blocked` dispatches
    /// `conflict_watch::on_resolved` when the PR later becomes
    /// mergeable, even though the parent's status never moved to
    /// `blocked`. Idempotent — a second call for the same
    /// `(work_item_id, attempt_id)` re-arms `cleared_at = NULL`.
    pub fn record_merge_conflict_in_flight(&self, work_item_id: &str, attempt_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let now = now_string();
        upsert_task_blocked_signal(&conn, work_item_id, "merge_conflict", Some(attempt_id), &now)?;
        Ok(())
    }

    /// Clear the `merge_conflict` signal from `task_blocked_signals`
    /// without requiring or modifying the parent task's `status`
    /// column. Used by `conflict_watch::on_resolved` when the parent
    /// was `in_review` the entire time (the conflict-resolution
    /// revision resolved the conflict while the parent stayed in
    /// Review). The task status is left unchanged; only the side-table
    /// row is cleared so `maybe_clear_blocked` doesn't re-fire.
    ///
    /// Returns `true` if a row was cleared, `false` if no active
    /// `merge_conflict` signal existed (idempotent on repeat calls).
    pub fn clear_merge_conflict_signal_only(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        let rows = conn.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason = 'merge_conflict'
                AND cleared_at IS NULL",
            params![work_item_id, now],
        )?;
        Ok(rows > 0)
    }

    /// WHERE-guarded flip of a chore/project_task from `in_review` to
    /// `blocked: ci_failure`. Mirrors
    /// [`Self::mark_chore_blocked_merge_conflict`] but for the CI
    /// signal — idempotent against second probes, gated on the row
    /// still being `in_review` for the same `pr_url`. Returns the
    /// updated task on transition; `Ok(None)` when the guard misses
    /// (row already blocked or moved by a human).
    ///
    /// `task_blocked_signals` is upserted with the matching
    /// `('ci_failure', attempt_id)` row so the multi-signal view
    /// stays in sync. The scalar `blocked_reason` cache is set to
    /// `'ci_failure'` only when no higher-priority signal already
    /// occupies the slot — the design's §Q2 priority order is
    /// (dependency > review_feedback > merge_conflict >
    /// ci_failure_exhausted > ci_failure).
    pub fn mark_chore_blocked_ci_failure(
        &self,
        work_item_id: &str,
        pr_url: &str,
        attempt_id: Option<&str>,
    ) -> Result<Option<Task>> {
        self.mark_chore_blocked_ci_signal(work_item_id, pr_url, attempt_id, "ci_failure")
    }

    /// Variant of [`Self::mark_chore_blocked_ci_failure`] for the
    /// budget-exhausted exit. Same WHERE guard but the
    /// `blocked_reason` scalar lands as `'ci_failure_exhausted'` (the
    /// UI surface for "engine has given up; please intervene"). The
    /// side-table row carries `reason='ci_failure_exhausted'` too so
    /// the multi-signal projection stays consistent.
    ///
    /// Idempotent for both the in_review → exhausted and the
    /// ci_failure → exhausted transitions — the WHERE clause matches
    /// either as long as the parent isn't already exhausted, the row
    /// hasn't been deleted, and the PR url still matches.
    pub fn mark_chore_blocked_ci_failure_exhausted(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        // Match either `in_review` (first failure, budget already 0) or
        // an active `ci_failure` row whose budget has now exhausted.
        let rows = crate::task_status_audit::execute(
            &tx,
            "mark_chore_blocked_ci_failure_exhausted",
            "engine",
            "UPDATE tasks
                SET status            = 'blocked',
                    blocked_reason    = 'ci_failure_exhausted',
                    ci_required_state = 'fail',
                    last_status_actor = 'engine',
                    updated_at        = ?3
              WHERE id = ?1
                AND pr_url = ?2
                AND deleted_at IS NULL
                AND (
                       status = 'in_review'
                    OR (status = 'blocked' AND blocked_reason = 'ci_failure')
                )",
            params![work_item_id, pr_url, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        upsert_task_blocked_signal(&tx, work_item_id, "ci_failure_exhausted", None, &now)?;
        crate::merge_intent_continuation::pause_for_review(
            &tx,
            work_item_id,
            "Merge paused: the CI-fix budget is spent and required checks still fail. Review the failing checks before merging again.",
        )?;
        let updated = query_task(&tx, work_item_id)?
            .with_context(|| format!("unknown task after ci_failure_exhausted flip: {work_item_id}"))?;
        tx.commit()?;
        Ok(Some(updated))
    }

    pub fn mark_chore_blocked_ci_signal(
        &self,
        work_item_id: &str,
        pr_url: &str,
        attempt_id: Option<&str>,
        reason: &str,
    ) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = crate::task_status_audit::execute(
            &tx,
            "mark_chore_blocked_ci_signal",
            "engine",
            "UPDATE tasks
                SET status             = 'blocked',
                    blocked_reason     = ?4,
                    blocked_attempt_id = COALESCE(?3, blocked_attempt_id),
                    ci_required_state  = 'fail',
                    last_status_actor  = 'engine',
                    updated_at         = ?5
              WHERE id = ?1
                AND status = 'in_review'
                AND pr_url = ?2
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, attempt_id, reason, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        upsert_task_blocked_signal(&tx, work_item_id, reason, attempt_id, &now)?;
        let updated = query_task(&tx, work_item_id)?
            .with_context(|| format!("unknown task after {reason} flip: {work_item_id}"))?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Symmetric CI retire path: flip a chore/project_task currently
    /// `blocked: ci_failure` (or `ci_failure_exhausted`) back to
    /// `in_review`, clear the reason / attempt-id columns, and stamp
    /// the matching `task_blocked_signals` rows as `cleared_at`.
    /// Idempotent — returns `Ok(None)` on WHERE-guard miss.
    pub fn clear_chore_blocked_ci_failure(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        self.clear_blocked_ci_failure(work_item_id, pr_url, false)
    }

    /// The un-park reconciliation's re-arm: flip a `blocked: ci_failure_exhausted`
    /// item back to `in_review` so its refreshed attempt budget can be spent.
    ///
    /// Unlike [`Self::clear_chore_blocked_ci_failure`], this touches only the
    /// exhausted reason and refuses a parked item, both checked in the same
    /// Immediate transaction as the write, so a re-park that lands between the
    /// reconciliation's own parked check and this write cannot be undone by it.
    /// The shared clear has no parking guard: a CI fix that was already running
    /// when the item was parked finishes normally, including its return to
    /// `in_review`. Idempotent — returns `Ok(None)` on a guard miss.
    pub fn rearm_exhausted_ci_block_unless_parked(&self, work_item_id: &str, pr_url: &str) -> Result<Option<Task>> {
        self.clear_blocked_ci_failure(work_item_id, pr_url, true)
    }

    fn clear_blocked_ci_failure(&self, work_item_id: &str, pr_url: &str, rearm_only: bool) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let cleared = clear_blocked_ci_failure_in_tx(&tx, work_item_id, pr_url, rearm_only, "engine")?;
        tx.commit()?;
        Ok(cleared)
    }

    /// CI analogue of [`Self::record_merge_conflict_in_flight`]. Upsert the
    /// `ci_failure` signal into `task_blocked_signals` without changing the
    /// parent task's `status` column. Called when an engine-triggered CI-fix
    /// revision is in flight and the parent should stay `in_review` — the
    /// #1007 parent-state model, now shared with the conflict path via
    /// `boss_engine::blocking_signal::SignalKind`.
    ///
    /// The active signal ensures `maybe_clear_blocked` dispatches
    /// `ci_watch::on_ci_resolved` when the PR's checks later go green, even
    /// though the parent's status never moved to `blocked`. Idempotent — a
    /// second call for the same `(work_item_id, attempt_id)` re-arms
    /// `cleared_at = NULL`.
    pub fn record_ci_failure_in_flight(&self, work_item_id: &str, attempt_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let now = now_string();
        upsert_task_blocked_signal(&conn, work_item_id, "ci_failure", Some(attempt_id), &now)?;
        Ok(())
    }

    /// CI analogue of [`Self::clear_merge_conflict_signal_only`]. Clear the
    /// `ci_failure` / `ci_failure_exhausted` signal from
    /// `task_blocked_signals` without requiring or modifying the parent
    /// task's `status` column. Used by `ci_watch::on_ci_resolved` when the
    /// parent was `in_review` the entire time (the CI-fix revision cleared
    /// the failure while the parent stayed in Review).
    ///
    /// Returns `true` if a row was cleared, `false` if no active CI signal
    /// existed (idempotent on repeat calls).
    pub fn clear_ci_failure_signal_only(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        let rows = conn.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason IN ('ci_failure', 'ci_failure_exhausted', 'ci_flaky_retriggered')
                AND cleared_at IS NULL",
            params![work_item_id, now],
        )?;
        Ok(rows > 0)
    }

    /// Effective CI attempt budget for `work_item_id`: per-PR override
    /// when set, falling back to the parent product's default (and
    /// finally the documented default of 3 if neither row carries a
    /// value). Capped at the documented hard limit of 10 to prevent a
    /// misconfigured product from spinning forever (design §Q3).
    pub fn effective_ci_budget(&self, work_item_id: &str) -> Result<i64> {
        let conn = self.connect()?;
        let raw: Option<(Option<i64>, i64)> = conn
            .query_row(
                "SELECT t.ci_attempt_budget,
                        COALESCE(p.ci_attempt_budget, 3) AS product_budget
                 FROM tasks t
                 JOIN products p ON p.id = t.product_id
                 WHERE t.id = ?1",
                params![work_item_id],
                |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((per_pr, product_default)) = raw else {
            return Ok(3);
        };
        let effective = per_pr.unwrap_or(product_default);
        Ok(effective.clamp(0, 10))
    }

    /// Snapshot of every active `task_blocked_signals` row for one
    /// work item. "Active" means `cleared_at IS NULL` — flapping
    /// signals are reset to active on re-observation via
    /// [`upsert_task_blocked_signal`] so a row only stays active while
    /// the underlying condition is still observed.
    ///
    /// Returned in `created_at ASC` order so the polymorphic clear
    /// path in the merge poller iterates oldest-first (mirrors the
    /// design's `maybe_clear_blocked` snippet — order doesn't affect
    /// correctness because each signal clears against its own probe
    /// condition, but the deterministic ordering keeps the log /
    /// activity-feed trail predictable).
    pub fn active_blocked_signals(&self, work_item_id: &str) -> Result<Vec<BlockedSignal>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT work_item_id, reason, attempt_id, created_at, cleared_at
             FROM task_blocked_signals
             WHERE work_item_id = ?1
               AND cleared_at IS NULL
             ORDER BY created_at ASC, reason ASC",
        )?;
        let rows = stmt.query_map([work_item_id], |row| {
            Ok(BlockedSignal {
                work_item_id: row.get(0)?,
                reason: row.get(1)?,
                attempt_id: row.get(2)?,
                created_at: row.get(3)?,
                cleared_at: row.get(4)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Re-upsert the `task_blocked_signals` row for `merge_conflict` when the
    /// parent task is already `blocked: merge_conflict` but the signal row
    /// was cleared (e.g. by the polymorphic-clear path that ran prematurely
    /// against a stale probe while the parent remained blocked).
    ///
    /// Returns `true` if the task IS `blocked: merge_conflict` (and the
    /// signal was upserted); `false` when the task is not in that state, which
    /// lets the caller distinguish a "human moved the row" miss from the
    /// stale-crz re-arm scenario. A `false` return means the caller should
    /// leave the row alone.
    pub fn rearm_blocked_merge_conflict_signal(&self, work_item_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let is_blocked: bool = tx
            .query_row(
                "SELECT 1 FROM tasks
                 WHERE id = ?1
                   AND status = 'blocked'
                   AND blocked_reason = 'merge_conflict'
                   AND deleted_at IS NULL",
                params![work_item_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !is_blocked {
            tx.commit()?;
            return Ok(false);
        }
        upsert_task_blocked_signal(&tx, work_item_id, "merge_conflict", None, &now)?;
        tx.commit()?;
        Ok(true)
    }

    /// CI analogue of [`Self::rearm_blocked_merge_conflict_signal`]. Re-upsert
    /// the `task_blocked_signals` row for the parent's current CI blocked
    /// reason when the parent is already `blocked: ci_failure` (or
    /// `ci_failure_exhausted`) but the signal row was cleared (e.g. by a
    /// polymorphic-clear that ran prematurely against a stale probe).
    ///
    /// Returns `true` if the task IS `blocked: ci_failure[_exhausted]` (and
    /// the signal was upserted); `false` when the task is not in that state,
    /// which lets the caller distinguish a "human moved the row" miss from
    /// the re-arm scenario. A `false` return means leave the row alone.
    pub fn rearm_blocked_ci_failure_signal(&self, work_item_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let reason: Option<String> = tx
            .query_row(
                "SELECT blocked_reason FROM tasks
                 WHERE id = ?1
                   AND status = 'blocked'
                   AND blocked_reason IN ('ci_failure', 'ci_failure_exhausted')
                   AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(reason) = reason else {
            tx.commit()?;
            return Ok(false);
        };
        upsert_task_blocked_signal(&tx, work_item_id, &reason, None, &now)?;
        tx.commit()?;
        Ok(true)
    }

    /// Read `tasks.blocked_reason` for a task currently in `status='blocked'`.
    /// Returns `Ok(None)` when the task is not blocked (or is soft-deleted,
    /// or does not exist). Used by the merge-poller's drift-guard fallback in
    /// `maybe_clear_blocked` to drive the retire path even when
    /// `task_blocked_signals` is empty after a stale probe cleared the signal.
    pub fn task_blocked_reason(&self, work_item_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT blocked_reason FROM tasks
             WHERE id = ?1
               AND status = 'blocked'
               AND blocked_reason IS NOT NULL
               AND deleted_at IS NULL",
            params![work_item_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Read the current `ci_attempts_used` counter for a work item.
    /// Defaults to 0 when the row or column is missing (the budget
    /// kicks in only when the parent first enters the CI-failure
    /// flow, so legacy in-flight rows return 0 here).
    pub fn get_ci_attempts_used(&self, work_item_id: &str) -> Result<i64> {
        let conn = self.connect()?;
        let used: Option<i64> = conn
            .query_row(
                "SELECT ci_attempts_used FROM tasks WHERE id = ?1",
                params![work_item_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        Ok(used.unwrap_or(0))
    }

    /// Seed budget usage in tests. Production charges atomically when
    /// `set_ci_remediation_revision_task_id` first links a fix revision.
    pub fn increment_ci_attempts_used(&self, work_item_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE tasks
                SET ci_attempts_used = ci_attempts_used + 1
              WHERE id = ?1
                AND deleted_at IS NULL",
            params![work_item_id],
        )?;
        Ok(())
    }

    /// Reset `ci_attempts_used` to 0 for `work_item_id`. Called by
    /// the CI-watch retire path on a successful cycle (design §Q3
    /// "Budget reset rules"). Idempotent.
    pub fn reset_ci_attempts_used(&self, work_item_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE tasks
                SET ci_attempts_used = 0
              WHERE id = ?1
                AND deleted_at IS NULL AND parked_at IS NULL",
            params![work_item_id],
        )?;
        Ok(())
    }

    /// Insert a `ci_remediations` row with `status='pending'`.
    /// Mirrors [`Self::insert_conflict_resolution`] but for the CI
    /// signal: the unique key includes the work item, trigger head, attempt
    /// kind, and branch failure's check name. Queue episodes use an empty
    /// check key. A repeat insert is a no-op (caller reads the
    /// existing row separately). `failed_checks` is the JSON-encoded
    /// snapshot the engine captured at trigger time; `consumes_budget`
    /// must be `1` for `attempt_kind='fix'` and `0` for `'retrigger'`.
    /// Phase 9 ships the worker-spawn wiring; this method is the
    /// Phase 8 detection-side seam used by `ci_watch`.
    pub fn insert_ci_remediation(&self, input: CiRemediationInsertInput) -> Result<Option<CiRemediation>> {
        self.insert_ci_remediation_with_queue_base(input, None)
    }

    pub fn insert_ci_remediation_with_queue_base(
        &self,
        input: CiRemediationInsertInput,
        queue_base_sha: Option<&str>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(inserted) =
            insert_ci_remediation_row(&tx, &input, queue_base_sha, CiRemediationInsertKind::Automatic)?
        else {
            tx.commit()?;
            return Ok(None);
        };
        // Adopt legacy queue authorization once; history, including withdrawal,
        // is authoritative and must never be replaced by an automatic repair.
        if input.failure_kind == "merge_queue_rebounce" && input.before_commit_sha.is_some() {
            crate::merge_intent_continuation::adopt_queue_request(
                &tx,
                &input.work_item_id,
                &input.pr_url,
                crate::merge_queue_rebounce_pr_head(&input.head_sha_at_trigger),
            )?;
        }
        tx.commit()?;
        Ok(Some(inserted))
    }

    /// Insert a human-granted extra `fix` attempt after automatic repair is
    /// exhausted. Uses a distinct `failure_check` (`human-granted:<n>`) so the
    /// unique key does not collide with the last automatic attempt on the same
    /// head. The automatic budget is unchanged; charging still happens when
    /// [`Self::set_ci_remediation_revision_task_id`] stamps the revision.
    ///
    /// Refuses inside the Immediate transaction when another granted row for
    /// this work item is still pending without a revision, or a live CI-fix
    /// revision already exists, so two concurrent grants cannot both queue.
    /// Stale unstamped granted rows are retired first (`grant_interrupted`).
    pub fn insert_granted_ci_remediation(
        &self,
        input: CiRemediationInsertInput,
        operator_note: Option<&str>,
    ) -> Result<CiRemediation> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        abandon_stale_unstamped_granted_in_tx(&tx, Some(&input.work_item_id))?;
        let pending_grant: i64 = tx.query_row(
            "SELECT COUNT(*) FROM ci_remediations
              WHERE work_item_id = ?1
                AND human_granted = 1
                AND revision_task_id IS NULL
                AND status IN ('pending', 'running')",
            params![input.work_item_id],
            |row| row.get(0),
        )?;
        if pending_grant > 0 {
            bail!("a CI-fix revision is already queued or running for this pull request");
        }
        let live = live_chain_writer_sql("t");
        let live_revision: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM tasks t
                  WHERE t.parent_task_id = ?1
                    AND t.kind = 'revision'
                    AND t.created_via LIKE 'ci-fix:%'
                    AND {live}
                    AND t.deleted_at IS NULL"
            ),
            params![input.work_item_id],
            |row| row.get(0),
        )?;
        if live_revision > 0 {
            bail!("a CI-fix revision is already queued or running for this pull request");
        }
        let prior_granted: i64 = tx.query_row(
            "SELECT COUNT(*) FROM ci_remediations WHERE work_item_id = ?1 AND human_granted = 1",
            params![input.work_item_id],
            |row| row.get(0),
        )?;
        let failure_check = format!("human-granted:{}", prior_granted + 1);
        let inserted = insert_ci_remediation_row(
            &tx,
            &input,
            None,
            CiRemediationInsertKind::Granted {
                failure_check: &failure_check,
                operator_note,
            },
        )?
        .context("granted ci_remediation insert returned no row")?;
        tx.commit()?;
        Ok(inserted)
    }

    /// Abandon an unstamped human-granted row so a dropped gather can be
    /// retried. No-ops when the row already has a revision or is terminal.
    pub fn abandon_unstamped_granted_ci_remediation(
        &self,
        attempt_id: &str,
        reason: &str,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status         = 'abandoned',
                    failure_reason = ?2,
                    finished_at    = COALESCE(finished_at, ?3)
              WHERE id = ?1
                AND human_granted = 1
                AND revision_task_id IS NULL
                AND status IN ('pending', 'running')",
            params![attempt_id, reason, now],
        )?;
        let abandoned = finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)?;
        if let Some(attempt) = abandoned.as_ref() {
            log_ci_remediation_abandoned(attempt, reason);
        }
        Ok(abandoned)
    }

    /// Abandon unstamped human-granted rows older than the gather budget.
    /// The merge poller calls this each pass so a crash mid-grant cannot
    /// wedge Try again until the next insert.
    pub fn abandon_stale_unstamped_granted_ci_remediations(&self) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = abandon_stale_unstamped_granted_in_tx(&tx, None)?;
        tx.commit()?;
        Ok(n)
    }

    /// Human-granted CI-fix attempts that actually spawned a revision.
    /// Abandoned grant rows (spawn refused) are excluded so the chip does
    /// not count a grant that never ran.
    pub fn count_granted_ci_attempts(&self, work_item_id: &str) -> Result<i64> {
        let conn = self.connect()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ci_remediations
              WHERE work_item_id = ?1
                AND human_granted = 1
                AND revision_task_id IS NOT NULL",
            params![work_item_id],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Whether a `ci_remediations` row already exists for this
    /// `(work_item_id, head_sha_at_trigger)` pair, terminal or not. The
    /// per-episode dedup check a queue-side failure detector (merge-queue
    /// rebounce, Trunk eviction) uses to decide whether a discovery round
    /// trip (e.g. a Buildkite log lookup) is worth making before falling
    /// through to [`Self::insert_ci_remediation`]'s own `INSERT OR IGNORE`
    /// guard — cheaper than that insert attempt when the caller wants to
    /// skip the surrounding work entirely for an already-handled episode.
    pub fn ci_remediation_exists_for_head_sha_at_trigger(
        &self,
        work_item_id: &str,
        head_sha_at_trigger: &str,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ci_remediations WHERE work_item_id = ?1 AND head_sha_at_trigger = ?2)",
            params![work_item_id, head_sha_at_trigger],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Merge-queue rebounce episode dedup during the head-key transition.
    ///
    /// Current writers store a namespaced attributed PR head in
    /// `head_sha_at_trigger` and the synthetic queue commit in
    /// `before_commit_sha`. The raw-head writer immediately before that
    /// transition and pre-transition rows storing the synthetic commit in
    /// **both** columns (and human
    /// suppressions / UNIQUE inserts keyed on that synthetic value). Match
    /// either SHA against either column so already-handled ejections and
    /// suppressions continue to short-circuit after deploy instead of
    /// re-minting remediations and burning non-refundable CI budget.
    /// Verified requeues archive the trigger as `mq:<head>@<queue-sha>`;
    /// those rows match only their captured queue SHA, not all future builds
    /// of the unchanged head.
    pub fn ci_remediation_exists_for_merge_queue_episode(
        &self,
        work_item_id: &str,
        pr_head_sha: &str,
        before_commit_sha: &str,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let exists: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM ci_remediations
                  WHERE work_item_id = ?1
                    AND failure_kind = 'merge_queue_rebounce'
                    AND (
                         head_sha_at_trigger = 'mq:' || ?2
                      OR head_sha_at_trigger = ?2
                      OR head_sha_at_trigger = ?3
                      OR before_commit_sha = ?2
                      OR before_commit_sha = ?3
                    )
             )",
            params![work_item_id, pr_head_sha, before_commit_sha],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Epoch-seconds boundary below which same-head queue failures are
    /// pre-requeue history. A verified requeue archives only the newest queue
    /// construction's dedup key, so older failures coalesced into the retired
    /// attempt after its detection no longer match any row. The boundary is
    /// the requeue itself: the persisted receipt's `enqueuedAt`, so a failure of the requeued construction (whose dequeue
    /// follows `enqueuedAt`) still mints. Rows without a recorded receipt time
    /// fall back to the attempt's creation, the best pre-receipt anchor.
    pub fn verified_requeue_boundary(&self, work_item_id: &str, pr_head_sha: &str) -> Result<Option<i64>> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT MAX(COALESCE(requeue_enqueued_at, CAST(created_at AS INTEGER))) FROM ci_remediations
             WHERE work_item_id = ?1 AND failure_kind = 'merge_queue_rebounce'
             AND failure_reason = 'verified_requeue' AND head_sha_at_trigger LIKE 'mq:' || ?2 || '@%'",
            params![work_item_id, pr_head_sha],
            |row| row.get(0),
        )?)
    }

    /// Replace the delivery-time receipt boundary with GitHub's authoritative time.
    pub fn correct_requeue_boundary(&self, attempt_id: &str, enqueued_at: i64) -> Result<()> {
        self.connect()?.execute(
            "UPDATE ci_remediations SET requeue_enqueued_at = ?2 WHERE id = ?1 AND failure_reason = 'verified_requeue'",
            params![attempt_id, enqueued_at],
        )?;
        Ok(())
    }

    /// Read a `ci_remediations` row by id, terminal or not. Returns
    /// `Ok(None)` for an unknown id. Used by the worker-marker
    /// handlers in `app.rs` to echo the post-update row back to the
    /// CLI and to snapshot pre-flip state for refund decisions.
    pub fn get_ci_remediation(&self, attempt_id: &str) -> Result<Option<CiRemediation>> {
        let conn = self.connect()?;
        query_ci_remediation(&conn, attempt_id)
    }

    /// Read-only list of `ci_remediations` rows for `boss engine ci
    /// list` (design Phase 11 #35). Shares the `ListFilterQuery`
    /// builder with [`Self::list_conflict_resolutions`], so the two
    /// agree on filter semantics by construction: filters are AND-ed;
    /// an empty
    /// `status` slice means "any status." Rows come back freshest first
    /// (`created_at DESC, id DESC`); `limit = None` returns every
    /// match — the CLI applies its own default cap.
    pub fn list_ci_remediations(
        &self,
        product_id: Option<&str>,
        statuses: &[String],
        work_item_id: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Vec<CiRemediation>> {
        let conn = self.connect()?;
        ListFilterQuery::new(
            "SELECT id, product_id, work_item_id, pr_url, pr_number,
                    head_branch, head_sha_at_trigger, head_sha_after,
                    attempt_kind, consumes_budget, failed_checks,
                    triage_class, log_excerpt, status, failure_reason,
                    cube_lease_id, cube_workspace_id, worker_id,
                    created_at, started_at, finished_at,
                    failure_kind, before_commit_sha, revision_task_id, queue_base_sha, failure_detail
             FROM ci_remediations WHERE 1=1",
        )
        .filter_product_id(product_id)
        .filter_work_item_id(work_item_id)
        .filter_status_in(statuses)
        .order_by_created_desc()
        .limit(limit)
        .collect(&conn, map_ci_remediation)
    }

    /// User-facing `boss engine ci retry` action — design Phase 11
    /// #35 / Q11 "manual escape hatch." Two side effects:
    ///
    /// 1. Reset `tasks.ci_attempts_used` to 0 so the next probe is not
    ///    gated by the budget.
    /// 2. When the parent is currently `blocked: ci_failure_exhausted`,
    ///    flip it back to `in_review` (the next merge-poller sweep
    ///    re-fires the auto-fix flow on the still-failing CI). The
    ///    matching `task_blocked_signals` row is stamped `cleared_at`.
    ///
    /// Returns the post-update [`CiBudgetSnapshot`] and a flag for
    /// whether the parent had actually been in the exhausted state at
    /// the time of the call (so the CLI can render "now unblocked"
    /// vs "counter reset only"). `Ok(None)` when `work_item_id` does
    /// not exist (or has been soft-deleted).
    pub fn retry_ci_remediation_for_work_item(&self, work_item_id: &str) -> Result<Option<(CiBudgetSnapshot, bool)>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Confirm the parent exists (and capture its current
        // blocked_reason). A missing parent → Ok(None) so the CLI can
        // surface "unknown work item" without conflating with the
        // counter-reset-only path.
        let row: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT status, blocked_reason FROM tasks
                  WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let Some((status, blocked_reason)) = row else {
            tx.commit()?;
            return Ok(None);
        };
        let now = now_string();
        // Always reset the counter — repeated retry calls are
        // idempotent at the counter level.
        tx.execute(
            "UPDATE tasks
                SET ci_attempts_used = 0,
                    updated_at       = ?2
              WHERE id = ?1
                AND deleted_at IS NULL",
            params![work_item_id, now],
        )?;
        let was_exhausted = matches!(
            (status.as_deref(), blocked_reason.as_deref()),
            (Some("blocked"), Some("ci_failure_exhausted"))
        );
        if was_exhausted {
            // Clear the parent's exhaustion: status → in_review, drop
            // blocked_reason / blocked_attempt_id. The merge-poller's
            // next sweep observes CI=Failing and re-enters the
            // detection flow naturally.
            crate::task_status_audit::execute(
                &tx,
                "retry_ci_remediation_for_work_item",
                "engine",
                "UPDATE tasks
                    SET status             = 'in_review',
                        blocked_reason     = NULL,
                        blocked_attempt_id = NULL,
                        last_status_actor  = 'engine',
                        updated_at         = ?2
                  WHERE id = ?1
                    AND status = 'blocked'
                    AND blocked_reason = 'ci_failure_exhausted'
                    AND deleted_at IS NULL",
                params![work_item_id, now],
            )?;
            // Clear the matching blocked-signal row so the side table
            // reflects the parent's transition out of the blocked set.
            tx.execute(
                "UPDATE task_blocked_signals
                    SET cleared_at = ?2
                  WHERE work_item_id = ?1
                    AND reason = 'ci_failure_exhausted'
                    AND cleared_at IS NULL",
                params![work_item_id, now],
            )?;
        }
        // Compute the post-update budget snapshot for the response.
        let per_pr_override: Option<i64> = tx
            .query_row(
                "SELECT ci_attempt_budget FROM tasks WHERE id = ?1",
                params![work_item_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .unwrap_or(None);
        let product_default: i64 = tx
            .query_row(
                "SELECT COALESCE(p.ci_attempt_budget, 3)
                   FROM tasks t
                   JOIN products p ON p.id = t.product_id
                  WHERE t.id = ?1",
                params![work_item_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(3);
        let used: i64 = tx
            .query_row(
                "SELECT ci_attempts_used FROM tasks WHERE id = ?1",
                params![work_item_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
        let post_blocked_reason: Option<String> = tx
            .query_row(
                "SELECT blocked_reason FROM tasks
                  WHERE id = ?1
                    AND status = 'blocked'
                    AND deleted_at IS NULL",
                params![work_item_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap_or(None);
        let recent_classifications = crate::ci_failure_classifications::list_for_work_item_in_conn(
            &tx,
            work_item_id,
            crate::ci_failure_classifications::MAX_BUDGET_SNAPSHOT_CLASSIFICATIONS,
        )
        .unwrap_or_default();
        tx.commit()?;
        let effective = per_pr_override.unwrap_or(product_default).clamp(0, 10);
        Ok(Some((
            CiBudgetSnapshot {
                work_item_id: work_item_id.to_owned(),
                per_pr_override,
                product_default,
                effective,
                used,
                blocked_reason: post_blocked_reason,
                recent_classifications,
            },
            was_exhausted,
        )))
    }

    /// Read the current [`CiBudgetSnapshot`] for `work_item_id`.
    /// Returns `Ok(None)` when the row is missing (or soft-deleted).
    /// Used by both the `boss engine ci budget show` verb and the
    /// retry path's response.
    pub fn ci_budget_snapshot(&self, work_item_id: &str) -> Result<Option<CiBudgetSnapshot>> {
        let conn = self.connect()?;
        let row: Option<CiBudgetRow> = conn
            .query_row(
                "SELECT t.ci_attempt_budget,
                        COALESCE(p.ci_attempt_budget, 3) AS product_default,
                        t.ci_attempts_used,
                        t.status,
                        t.blocked_reason
                 FROM tasks t
                 JOIN products p ON p.id = t.product_id
                 WHERE t.id = ?1
                   AND t.deleted_at IS NULL",
                params![work_item_id],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((per_pr_override, product_default, used, status, blocked_reason)) = row else {
            return Ok(None);
        };
        let effective = per_pr_override.unwrap_or(product_default).clamp(0, 10);
        let blocked_reason = match status.as_deref() {
            Some("blocked") => blocked_reason,
            _ => None,
        };
        let recent_classifications = crate::ci_failure_classifications::list_for_work_item_in_conn(
            &conn,
            work_item_id,
            crate::ci_failure_classifications::MAX_BUDGET_SNAPSHOT_CLASSIFICATIONS,
        )
        .unwrap_or_default();
        Ok(Some(CiBudgetSnapshot {
            work_item_id: work_item_id.to_owned(),
            per_pr_override,
            product_default,
            effective,
            used,
            blocked_reason,
            recent_classifications,
        }))
    }

    /// Set (or clear) `tasks.ci_attempt_budget` for `work_item_id`.
    /// `None` clears the override (the product default applies).
    /// `Some(n)` is clamped server-side to `0..=10` per the design's
    /// reserved range. Returns the post-update [`CiBudgetSnapshot`];
    /// `Ok(None)` when the work item does not exist.
    pub fn set_ci_attempt_budget(&self, work_item_id: &str, budget: Option<i64>) -> Result<Option<CiBudgetSnapshot>> {
        let clamped = budget.map(|b| b.clamp(0, 10));
        let now = now_string();
        let rows = {
            let conn = self.connect()?;
            conn.execute(
                "UPDATE tasks
                    SET ci_attempt_budget = ?2,
                        updated_at        = ?3
                  WHERE id = ?1
                    AND deleted_at IS NULL",
                params![work_item_id, clamped, now],
            )?
        };
        if rows == 0 {
            return Ok(None);
        }
        self.ci_budget_snapshot(work_item_id)
    }

    /// Unified [`EngineAttemptListEntry`] projection across the three
    /// attempt subsystems (`conflict_resolutions`, `rebase_attempts`,
    /// `ci_remediations`). Filters are AND-ed; `kinds` is the set of
    /// kind discriminators to include (empty == all three);
    /// `statuses` and `work_item_id` apply within each kind's own
    /// schema. Backs `boss engine attempts list` (design Phase 11 #36).
    ///
    /// `rebase_attempts` is the auto-rebase flow's table — it is
    /// guarded with `table_exists` because its DDL ships with
    /// `auto-rebase-stacked-prs.md`, which has not landed at the time
    /// this method does. When the table isn't there, the rebase kind
    /// silently contributes zero rows.
    pub fn list_engine_attempts(
        &self,
        kinds: &[String],
        product_id: Option<&str>,
        statuses: &[String],
        work_item_id: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Vec<EngineAttemptListEntry>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }

        let want_conflict = kinds.is_empty() || kinds.iter().any(|k| k == "conflict");
        let want_rebase = kinds.is_empty() || kinds.iter().any(|k| k == "rebase");
        let want_ci = kinds.is_empty() || kinds.iter().any(|k| k == "ci");
        let mut out: Vec<EngineAttemptListEntry> = Vec::new();
        if want_conflict {
            for c in self.list_conflict_resolutions(product_id, statuses, work_item_id, None)? {
                out.push(self.remediation_entry(c.list_entry()));
            }
        }
        if want_ci {
            for r in self.list_ci_remediations(product_id, statuses, work_item_id, None)? {
                out.push(self.remediation_entry(r.list_entry()));
            }
        }
        if want_rebase {
            let conn = self.connect()?;
            if table_exists(&conn, "rebase_attempts")? {
                // The rebase_attempts schema is established by the
                // auto-rebase-stacked-prs flow. We project a minimal
                // set of columns matching what we project for the
                // other kinds, tolerating columns that may not exist
                // yet by reading defensively. Today only the test
                // shim's DDL is in the tree (id / dependent_pr_url /
                // status); the production table will add timestamps
                // and product_id.
                let rows = ListFilterQuery::new(
                    "SELECT id,
                            COALESCE(product_id, '') AS product_id,
                            dependent_pr_url AS pr_url,
                            status,
                            COALESCE(failure_reason, NULL) AS failure_reason,
                            COALESCE(created_at, '') AS created_at,
                            started_at,
                            finished_at
                     FROM rebase_attempts WHERE 1=1",
                )
                .filter_product_id(product_id)
                .filter_status_in(statuses)
                .order_by_created_desc()
                .collect(&conn, |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                    ))
                })?;
                for r in rows {
                    let (id, pid, pr_url, status, fr, created_at, started_at, finished_at) = r;
                    out.push(EngineAttemptListEntry {
                        kind: "rebase".into(),
                        id,
                        product_id: pid,
                        // rebase_attempts is keyed on PR URL today;
                        // no work_item_id projection yet.
                        work_item_id: None,
                        pr_url,
                        status,
                        failure_reason: fr,
                        created_at,
                        started_at,
                        finished_at,
                        extra: Default::default(),
                    });
                }
            }
        }
        // Merge by created_at DESC so the unified list is freshest-first.
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        if let Some(cap) = limit {
            out.truncate(cap as usize);
        }
        Ok(out)
    }

    /// Latest non-terminal `ci_remediations` row for `work_item_id`,
    /// or `None`. Used by `ci_watch` to detect "an attempt is already
    /// in flight" and by the retire path to find the row to flip to
    /// `succeeded` when the next probe reports CI back at clean.
    /// Note the `LIMIT 1`: this returns only the NEWEST active attempt.
    /// Two episodes can legitimately be active at once for one work item
    /// (`on_queue_side_failure_detected` deliberately inserts a fresh
    /// attempt for a back-to-back second event, and the
    /// `(work_item_id, head_sha_at_trigger, attempt_kind)` unique key admits
    /// it), and while that happens the older row is invisible to every
    /// consumer of this read. That is survivable only because the settle
    /// paths sweep the whole work item rather than the row this read picked:
    /// see [`Self::abandon_active_ci_remediations_for_work_item`], which
    /// `clear_resolved_signal_in_tx` (the poller retire paths and the
    /// progression `clear-signal` verb) and `on_pr_merged` both call. Do not
    /// add a consumer that assumes this row is the ONLY active attempt.
    pub fn active_ci_remediation_for_work_item(&self, work_item_id: &str) -> Result<Option<CiRemediation>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, product_id, work_item_id, pr_url, pr_number,
                    head_branch, head_sha_at_trigger, head_sha_after,
                    attempt_kind, consumes_budget, failed_checks,
                    triage_class, log_excerpt, status, failure_reason,
                    cube_lease_id, cube_workspace_id, worker_id,
                    created_at, started_at, finished_at,
                    failure_kind, before_commit_sha, revision_task_id, queue_base_sha, failure_detail
             FROM ci_remediations
             WHERE work_item_id = ?1
               AND status IN ('pending', 'running')
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query_map([work_item_id], map_ci_remediation)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Returns `true` when [`Self::in_flight_ci_fix_revision`] finds a live
    /// engine-triggered CI-fix revision for `work_item_id`.
    pub fn has_in_flight_ci_fix_revision(&self, work_item_id: &str) -> Result<bool> {
        Ok(self.in_flight_ci_fix_revision(work_item_id)?.is_some())
    }

    /// The live engine-triggered CI-fix revision (`created_via LIKE
    /// 'ci-fix:%'`) for the chore `work_item_id`, if any — a live writer
    /// per `live_chain_writer_sql` (`todo` / `active`, or `blocked`
    /// waiting on a dependency or still holding a live execution).
    /// A `blocked: worker_failed` or
    /// `blocked: spawning_attempt_retired_unsuccessfully` revision
    /// with no live execution is not in flight: its worker has
    /// stopped, and treating it as a writer would strand the next
    /// CI-fix behind a row that never runs again.
    ///
    /// The associated `ci_remediations` row is included even when that
    /// ledger row is already terminal: the primary gate (status IN
    /// (`pending`, `running`)) can pass after
    /// `try_retire_cleared_blocking_signal` marks the row `succeeded`
    /// while the revision worker is still running. `remediation_attempt_id`
    /// is `None` when no ledger row exists for the live revision.
    ///
    /// Used by `boss_engine::ci_watch::on_ci_failure_detected` as a
    /// secondary pre-flight gate so a new CI-fix revision does not spawn
    /// concurrently with the prior one.
    pub fn in_flight_ci_fix_revision(&self, work_item_id: &str) -> Result<Option<InFlightCiFixRevision>> {
        let conn = self.connect()?;
        let live = live_chain_writer_sql("t");
        let revision: Option<(String, String)> = conn
            .query_row(
                &format!(
                    "SELECT t.id, t.created_via
                 FROM tasks t
                 WHERE t.parent_task_id = ?1
                   AND t.kind = 'revision'
                   AND t.created_via LIKE 'ci-fix:%'
                   AND {live}
                   AND t.deleted_at IS NULL
                 ORDER BY t.created_at DESC, t.id DESC
                 LIMIT 1"
                ),
                params![work_item_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((revision_id, created_via)) = revision else {
            return Ok(None);
        };
        let rem_by_fk: Option<String> = conn
            .query_row(
                "SELECT id FROM ci_remediations
                  WHERE revision_task_id = ?1
                  ORDER BY created_at DESC, id DESC
                  LIMIT 1",
                params![&revision_id],
                |row| row.get(0),
            )
            .optional()?;
        let remediation_attempt_id = match rem_by_fk {
            Some(id) => Some(id),
            None => match created_via.strip_prefix(CREATED_VIA_CI_FIX_PREFIX) {
                Some(id) if !id.is_empty() => conn
                    .query_row("SELECT id FROM ci_remediations WHERE id = ?1", params![id], |row| {
                        row.get(0)
                    })
                    .optional()?,
                _ => None,
            },
        };
        Ok(Some(InFlightCiFixRevision {
            revision_id,
            remediation_attempt_id,
        }))
    }

    /// Does the work item have a `ci_failure_suppressions` row for
    /// `head_sha`? Set by manual moves out of `blocked: ci_failure`
    /// to keep the next probe from immediately re-flipping the row
    /// (design §Q5 manual-override behaviour). The suppression is
    /// scoped to one head sha — a fresh push invalidates it.
    pub fn is_ci_failure_suppressed(&self, work_item_id: &str, head_sha: &str) -> Result<bool> {
        let conn = self.connect()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ci_failure_suppressions
              WHERE work_item_id = ?1 AND head_sha = ?2",
            params![work_item_id, head_sha],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }

    /// Like [`Self::is_ci_failure_suppressed`], but true when *either*
    /// SHA matches a suppression row. Used by merge-queue rebounce so a
    /// human override recorded against the pre-transition synthetic
    /// `head_sha_at_trigger` still suppresses after the detector keys
    /// episodes on the attributed PR head.
    pub fn is_ci_failure_suppressed_for_either(
        &self,
        work_item_id: &str,
        head_sha_a: &str,
        head_sha_b: &str,
    ) -> Result<bool> {
        if head_sha_a == head_sha_b {
            return self.is_ci_failure_suppressed(work_item_id, head_sha_a);
        }
        let conn = self.connect()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ci_failure_suppressions
              WHERE work_item_id = ?1 AND (head_sha = ?2 OR head_sha = ?3)",
            params![work_item_id, head_sha_a, head_sha_b],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }

    /// Record an `InFlight` observation for `(work_item_id, head_sha)`
    /// and return the row that is now durably persisted. On the first
    /// observation for the pair, `first_observed_at` is stamped to
    /// `now`; subsequent calls find the existing row and leave it
    /// alone (so elapsed-time math always reads from the *first*
    /// observation, never the most recent). Per design Phase 12 #39.
    pub fn observe_ci_in_flight(&self, work_item_id: &str, head_sha: &str) -> Result<CiInFlightObservation> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        tx.execute(
            "INSERT OR IGNORE INTO ci_inflight_observations
                 (work_item_id, head_sha, first_observed_at, alert_level_emitted)
             VALUES (?1, ?2, ?3, 'none')",
            params![work_item_id, head_sha, now],
        )?;
        let row: (String, String) = tx.query_row(
            "SELECT first_observed_at, alert_level_emitted
               FROM ci_inflight_observations
              WHERE work_item_id = ?1 AND head_sha = ?2",
            params![work_item_id, head_sha],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        tx.commit()?;
        Ok(CiInFlightObservation {
            work_item_id: work_item_id.to_owned(),
            head_sha: head_sha.to_owned(),
            first_observed_at: row.0,
            alert_level_emitted: row.1,
        })
    }

    /// Record that the engine emitted a never-starts alert at `level`
    /// for the row keyed by `(work_item_id, head_sha)`. Levels are
    /// monotonic in observation time (`none → warn → alert`); callers
    /// pass the level they're emitting *now* and the WHERE guard
    /// ensures we never downgrade. The write is idempotent — a
    /// repeated emit of the same level is a no-op.
    pub fn mark_ci_inflight_alert_level(&self, work_item_id: &str, head_sha: &str, level: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE ci_inflight_observations
                SET alert_level_emitted = ?3
              WHERE work_item_id = ?1
                AND head_sha = ?2
                AND alert_level_emitted != ?3
                AND (alert_level_emitted = 'none'
                     OR (alert_level_emitted = 'warn' AND ?3 = 'alert'))",
            params![work_item_id, head_sha, level],
        )?;
        Ok(())
    }

    /// Drop any `ci_inflight_observations` rows for `work_item_id`.
    /// Called from the CI-watch detect (Failing) and retire (Clean)
    /// paths so an in-flight observation row doesn't linger past the
    /// state the alert was tracking. Cheap — typically zero rows.
    pub fn clear_ci_inflight_observations(&self, work_item_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "DELETE FROM ci_inflight_observations WHERE work_item_id = ?1",
            params![work_item_id],
        )?;
        Ok(())
    }

    /// Count `ci_remediations` rows for `work_item_id` created within
    /// the last `window_secs` seconds. Used by the Phase 12 #40 churn
    /// guard: a manual `boss engine ci retry` invocation that pushes
    /// the count to ≥5 over the last hour signals the engine should
    /// rate-limit the next retry until the user explicitly overrides.
    pub fn count_recent_ci_remediations(&self, work_item_id: &str, window_secs: i64) -> Result<i64> {
        let conn = self.connect()?;
        let now_secs = boss_engine_utils::epoch_time::now_epoch_secs();
        let cutoff = now_secs.saturating_sub(window_secs);
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ci_remediations
              WHERE work_item_id = ?1
                AND CAST(created_at AS INTEGER) >= ?2",
            params![work_item_id, cutoff],
            |row| row.get(0),
        )?;
        Ok(n)
    }

    /// Phase 12 #40 — churn guard for the `boss engine ci retry`
    /// verb. The retry path bumps `ci_attempts_used` back to 0 and
    /// re-fires the auto-fix flow; calling it repeatedly without
    /// addressing the underlying failure puts the chore in a tight
    /// retry loop. We rate-limit when the work item has ≥
    /// [`CI_CHURN_LIMIT`] `ci_remediations` rows created in the last
    /// hour. The verb implementation passes the user-supplied
    /// `--force` override through `allow_override`; with the override
    /// set, the function always returns `false` so the engine still
    /// fires the retry (but the caller is expected to surface a loud
    /// warning to the user before doing so).
    pub fn is_ci_retry_rate_limited(&self, work_item_id: &str, allow_override: bool) -> Result<bool> {
        if allow_override {
            return Ok(false);
        }
        let count = self.count_recent_ci_remediations(work_item_id, CI_CHURN_WINDOW_SECS)?;
        Ok(count >= CI_CHURN_LIMIT)
    }

    /// Flip a pending `ci_remediations` attempt to `succeeded` and
    /// stamp `head_sha_after` if known. Idempotent — a row already
    /// terminal returns `Ok(None)` and writes nothing.
    pub fn mark_ci_remediation_succeeded(
        &self,
        attempt_id: &str,
        head_sha_after: Option<&str>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let updated = mark_ci_remediation_succeeded_in_tx(&tx, attempt_id, head_sha_after)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Honor a *validated-green* "no CI to fix" signal atomically.
    ///
    /// Called only after the engine has independently re-probed live
    /// CI and verified every required check passing on the PR's current
    /// head SHA (the `boss engine ci mark-noop` validation gate). Two
    /// effects in one transaction:
    ///
    /// 1. Flip a non-terminal (`pending`/`running`) attempt to the
    ///    terminal `succeeded` status, stamping the validated
    ///    `head_sha_after` and a `validated_green` audit discriminator
    ///    in `failure_reason`. Making the row terminal is what stops
    ///    the stranded-rescue re-dispatch (its query requires
    ///    `status='pending'`).
    /// 2. Transition the parent OUT of the remediation loop: clear
    ///    `blocked: ci_failure` / `ci_failure_exhausted` back to
    ///    `in_review`, clear any active in-flight CI signal (the shared
    ///    in_review-with-revision model, where the parent's status
    ///    never moved to `blocked`), and reset `ci_attempts_used` so
    ///    the next failure gets a fresh budget (design §Q3).
    ///
    /// The task / signal UPDATEs mirror
    /// [`Self::clear_chore_blocked_ci_failure`] and
    /// [`Self::clear_ci_failure_signal_only`]; they are inlined here so
    /// the parent's retire is atomic with the attempt's status flip
    /// rather than three separate connections that could tear on a
    /// crash. Idempotent: a row already terminal returns `Ok(None)` and
    /// writes nothing (the caller echoes the existing receipt).
    pub fn mark_ci_remediation_validated_green(
        &self,
        attempt_id: &str,
        head_sha: Option<&str>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status         = 'succeeded',
                    head_sha_after = COALESCE(?2, head_sha_after),
                    failure_reason = COALESCE(failure_reason, 'validated_green'),
                    finished_at    = COALESCE(finished_at, ?3)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, head_sha, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let updated = query_ci_remediation(&tx, attempt_id)?
            .with_context(|| format!("unknown ci_remediation after validated-green retire: {attempt_id}"))?;
        let work_item_id = updated.work_item_id.clone();
        let pr_url = updated.pr_url.clone();
        // Parent transition out of the loop (mirrors
        // `clear_chore_blocked_ci_failure`): only fires when the parent
        // is actually `blocked: ci_failure[_exhausted]` on this PR.
        crate::task_status_audit::execute(
            &tx,
            "mark_ci_remediation_validated_green",
            "engine",
            "UPDATE tasks
                SET status             = 'in_review',
                    blocked_reason     = NULL,
                    blocked_attempt_id = NULL,
                    last_status_actor  = 'engine',
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'blocked'
                AND blocked_reason IN ('ci_failure', 'ci_failure_exhausted')
                AND pr_url = ?2
                AND deleted_at IS NULL",
            params![work_item_id, pr_url, now],
        )?;
        // Clear any active CI blocked signal (covers both the blocked
        // model above and the in_review-with-revision model where the
        // status never moved). Mirrors `clear_ci_failure_signal_only`.
        tx.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason IN ('ci_failure', 'ci_failure_exhausted', 'ci_flaky_retriggered')
                AND cleared_at IS NULL",
            params![work_item_id, now],
        )?;
        // A completed cycle resets the per-PR attempt counter.
        tx.execute(
            "UPDATE tasks
                SET ci_attempts_used = 0
              WHERE id = ?1
                AND deleted_at IS NULL",
            params![work_item_id],
        )?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Flip a `ci_remediations` attempt to `running` and stamp the
    /// coordinator-owned spawn metadata (lease, workspace, worker
    /// pane). Mirrors [`Self::mark_conflict_resolution_running`].
    /// Used by the Phase 9 spawn-flow wiring and by Phase 10 #33's
    /// completion finalizer tests. Idempotent over a row already in
    /// `running` — the WHERE guard accepts both `pending` and
    /// `running` so a re-spawn after engine restart re-stamps the
    /// columns without rejecting.
    pub fn mark_ci_remediation_running(
        &self,
        attempt_id: &str,
        cube_lease_id: &str,
        cube_workspace_id: &str,
        worker_id: &str,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status            = 'running',
                    cube_lease_id     = ?2,
                    cube_workspace_id = ?3,
                    worker_id         = ?4,
                    started_at        = COALESCE(started_at, ?5)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, cube_lease_id, cube_workspace_id, worker_id, now],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)
    }

    /// Flip a non-terminal `ci_remediations` attempt to `failed` with
    /// `failure_reason`. Mirrors
    /// [`Self::mark_conflict_resolution_failed`]. Used by the
    /// completion-path catch-all (design Phase 10 #33) when a worker
    /// exits without pushing and without calling
    /// `boss engine ci mark-failed` to classify its own outcome —
    /// the engine defaults to `failure_reason='no_push_no_classification'`.
    /// Idempotent — a row already terminal returns `Ok(None)`.
    pub fn mark_ci_remediation_failed(&self, attempt_id: &str, reason: &str) -> Result<Option<CiRemediation>> {
        self.mark_ci_remediation_failed_applied(attempt_id, reason, None)
    }

    /// [`Self::mark_ci_remediation_failed`] that also records a spoke
    /// submission's result in the same transaction, so a crash cannot leave
    /// the attempt failed with no result row.
    pub fn mark_ci_remediation_failed_applied(
        &self,
        attempt_id: &str,
        reason: &str,
        application: Option<crate::SpokeWriteApplication<'_>>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status         = 'failed',
                    failure_reason = ?2,
                    finished_at    = COALESCE(finished_at, ?3)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, reason, now],
        )?;
        if rows > 0 {
            crate::spoke_projection::record_application_on(&tx, application)?;
        }
        finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)
    }

    /// Abandon every `pending` or `running` `ci_remediations` row for
    /// `work_item_id` in one shot, stamping `reason` as the
    /// `failure_reason`. Two callers, both meaning "this work item's CI
    /// question is settled, so nothing still open about it is actionable":
    /// `ci_watch::on_pr_merged` (`'pr_merged'`) and `ci_watch::on_ci_resolved`
    /// (`'superseded_by_resolved_ci'`).
    ///
    /// Returns the rows it abandoned, so the caller can also close the
    /// revision tasks they spawned — an abandoned attempt whose revision is
    /// left `todo` would otherwise dispatch a worker to fix CI that is
    /// already green.
    ///
    /// This is the sweep that keeps [`Self::active_ci_remediation_for_work_item`]'s
    /// `LIMIT 1` honest on the retire path: that read returns only the newest
    /// active row, so any older one is invisible to it. Without this, an
    /// older `pending` row survived its episode's resolution forever, kept
    /// re-arming the "ci failing" badge from `sendListCiRemediations` on
    /// every app restart, and was never retired by anything.
    ///
    /// `include_queue_side` gates whether a queue-side row (`failure_kind`
    /// `trunk_queue_eviction` / `merge_queue_rebounce`) is eligible to be
    /// swept. A green head-branch CI probe does not validate a queue-side
    /// failure — that failure lived on the queue's synthetic commit, so
    /// head CI is green *by construction* regardless of whether the
    /// queue-side issue is actually resolved (see the same guard in
    /// `ci_watch::on_ci_resolved` and `on_ci_in_flight_supersedes_failure`).
    /// `ci_watch::on_pr_merged` passes `true`: the PR merging settles every
    /// open CI question unconditionally, queue-side included.
    /// `clear_resolved_signal_in_tx`'s sweep passes `true` only when the
    /// attempt it just retired was itself queue-side (the back-to-back
    /// eviction case, where sweeping the older queue-side episode is
    /// correct), and `false` otherwise, so a queue-side row is never
    /// silently closed on evidence that cannot speak to it.
    pub fn abandon_active_ci_remediations_for_work_item(
        &self,
        work_item_id: &str,
        reason: &str,
        include_queue_side: bool,
    ) -> Result<Vec<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let abandoned =
            abandon_active_ci_remediations_for_work_item_in_tx(&tx, work_item_id, reason, include_queue_side)?;
        tx.commit()?;
        Ok(abandoned)
    }

    /// Engine-side abandon for a `ci_remediations` attempt. Used for
    /// the budget-exhausted / opt-out / suppression paths — the
    /// engine declined to spawn, so the attempt row never ran.
    pub fn mark_ci_remediation_abandoned(&self, attempt_id: &str, reason: &str) -> Result<Option<CiRemediation>> {
        self.mark_ci_remediation_abandoned_with_head(attempt_id, reason, None)
    }

    /// Record the superseding head for later failed-CI correlation.
    pub fn mark_ci_remediation_abandoned_with_head(
        &self,
        attempt_id: &str,
        reason: &str,
        head_sha_after: Option<&str>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        // A superseded merge-queue attempt whose revision pushed a fix keeps
        // that pushed head, so a merge request can follow the fix through.
        let pushed = match head_sha_after {
            None if reason == "merge_queue_trigger_superseded" => {
                revision_pushed_head_for_attempt(&tx, "ci_remediations", attempt_id)?
            }
            _ => None,
        };
        let head_sha_after = head_sha_after.or(pushed.as_deref());
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status         = 'abandoned',
                    failure_reason = ?2,
                    head_sha_after = COALESCE(?4, head_sha_after),
                    finished_at    = COALESCE(finished_at, ?3)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, reason, now, head_sha_after],
        )?;
        let abandoned = finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)?;
        if let Some(attempt) = abandoned.as_ref() {
            log_ci_remediation_abandoned(attempt, reason);
        }
        Ok(abandoned)
    }

    /// Stamp the soft-FK from a `ci_remediations` trigger-ledger row to the
    /// `kind=revision` task the CI-fix producer spawned (design Q2 reverse
    /// link / Phase 4 cutover). Mirrors
    /// [`Self::set_conflict_resolution_revision_task_id`]. Set by
    /// `ci_watch::on_ci_failure_detected` immediately after `create_revision`
    /// succeeds. The first link charges budget in the same transaction;
    /// repeated links never charge again. `Ok(None)` for an unknown attempt.
    ///
    /// Once set, this row is owned by the revision substrate: the dormant
    /// `ci_remediation` rescue path skips it (its query filters
    /// `revision_task_id IS NULL`), so the old execution kind is never
    /// re-dispatched for a revision-backed `fix` attempt.
    pub fn set_ci_remediation_revision_task_id(
        &self,
        attempt_id: &str,
        revision_task_id: &str,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Charge atomically with the first successful revision link. Re-linking
        // or redispatching the same attempt cannot spend another slot.
        tx.execute(
            "UPDATE tasks SET ci_attempts_used = ci_attempts_used + 1
             WHERE id = (SELECT work_item_id FROM ci_remediations
                         WHERE id = ?1 AND revision_task_id IS NULL AND consumes_budget = 1)",
            [attempt_id],
        )?;
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET revision_task_id = ?2
              WHERE id = ?1",
            params![attempt_id, revision_task_id],
        )?;
        if let Some(attempt) = query_ci_remediation(&tx, attempt_id)? {
            let disarmed = tx.execute(
                "UPDATE github_merge_intents SET status = 'disarm_pending'
                        WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
                params![attempt.work_item_id, attempt.pr_url],
            )?;
            if disarmed > 0 {
                let detail = serde_json::json!({"source": "ci_repair", "status_label": "Merge requested: waiting for automatic CI repair", "paused_label": "Merge requested: waiting for automatic CI repair"}).to_string();
                tx.execute(
                    "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = ?3 WHERE id = ?1 AND pr_url = ?2",
                    params![attempt.work_item_id, attempt.pr_url, detail],
                )?;
            }
        }
        finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)
    }

    /// Store the engine-collected log tail on a pending `ci_remediations`
    /// attempt. Mirrors [`Self::set_conflict_resolution_diagnosis`]; the
    /// coordinator calls this pre-spawn (Phase 9 #27) after running the
    /// per-provider `CiLogReader::read_log_tail`. Idempotent — overwriting
    /// is fine because the row is `pending` and the worker hasn't read
    /// it yet. `Ok(None)` when the id is missing.
    pub fn set_ci_remediation_log_excerpt(&self, attempt_id: &str, log_excerpt: &str) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET log_excerpt = ?2
              WHERE id = ?1",
            params![attempt_id, log_excerpt],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)
    }

    /// Store the mint-time failure-detail JSON on a `ci_remediations` row.
    /// Write once before linking a revision; retries cannot replace a used snapshot.
    /// Returns `Ok(None)` when missing, linked, or already gathered.
    pub fn set_ci_remediation_failure_detail(
        &self,
        attempt_id: &str,
        failure_detail: &str,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET failure_detail = ?2
              WHERE id = ?1 AND revision_task_id IS NULL
                AND (failure_detail IS NULL OR
                     json_extract(failure_detail, '$.reason') = 'not_gathered_on_path')",
            params![attempt_id, failure_detail],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)
    }

    /// Record the worker's post-log triage decision on a `running`
    /// attempt. Values per design §Q4: `'tractable'`, `'flaky_or_infra'`,
    /// `'unfixable'`. Pure metadata column — no state machine effect.
    /// Idempotent overwrite.
    pub fn set_ci_remediation_triage_class(
        &self,
        attempt_id: &str,
        triage_class: &str,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET triage_class = ?2
              WHERE id = ?1",
            params![attempt_id, triage_class],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_ci_remediation)
    }

    /// Record that a CI-remediation worker classified the failure as
    /// flaky/infra and re-triggered the failing job instead of pushing a
    /// code change (`boss engine ci mark-retriggered`). Two atomic effects:
    ///
    /// 1. Flip a non-terminal (`pending`/`running`) attempt to the terminal
    ///    `retriggered` status, COALESCE `triage_class = 'flaky_or_infra'`
    ///    (the retrigger *is* the flaky verdict, even if the worker never
    ///    called `classify`), and stamp `finished_at`. Making the row
    ///    terminal stops the on-Stop catch-all
    ///    (`finalize_ci_remediation_attempt`) from re-marking it `failed`
    ///    and re-entering the probe loop.
    /// 2. Upsert the `ci_flaky_retriggered` blocked signal on the parent —
    ///    WITHOUT moving the parent to `status='blocked'`. The signal both
    ///    surfaces a flake tag on the task card and is consulted by the
    ///    completion path to park the worker instead of nudging it for a
    ///    diff that will never exist.
    ///
    /// Idempotent: a row already terminal returns `Ok(None)` and writes
    /// nothing (so the signal is not re-armed on a duplicate marker).
    pub fn mark_ci_remediation_retriggered(&self, attempt_id: &str) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status       = 'retriggered',
                    triage_class = COALESCE(triage_class, 'flaky_or_infra'),
                    finished_at  = COALESCE(finished_at, ?2)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, now],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let updated = query_ci_remediation(&tx, attempt_id)?
            .with_context(|| format!("unknown ci_remediation after retrigger: {attempt_id}"))?;
        upsert_task_blocked_signal(
            &tx,
            &updated.work_item_id,
            boss_protocol::BLOCKED_REASON_CI_FLAKY_RETRIGGERED,
            Some(attempt_id),
            &now,
        )?;
        ci_repair_outcomes::mark_exclusion_in_tx(&tx, attempt_id, CiRepairExclusion::Retrigger, &updated)?;
        tx.commit()?;
        Ok(Some(updated))
    }

    /// Does the work item carry an active (`cleared_at IS NULL`)
    /// `ci_flaky_retriggered` signal? Consulted by the completion path's
    /// on-Stop nudge gate: a parent whose last CI failure was deflected to
    /// infra and re-triggered must be parked (awaiting CI retry / human
    /// decision), not probed for a code change.
    pub fn has_active_ci_flaky_retrigger_signal(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM task_blocked_signals
              WHERE work_item_id = ?1
                AND reason = ?2
                AND cleared_at IS NULL",
            params![work_item_id, boss_protocol::BLOCKED_REASON_CI_FLAKY_RETRIGGERED],
            |row| row.get(0),
        )?;
        Ok(n > 0)
    }

    /// Clear any active `ci_flaky_retriggered` signal for `work_item_id`,
    /// stamping `cleared_at`. Called when a fresh remediation attempt
    /// supersedes the prior flaky verdict (a new red push), so a stale
    /// flake tag does not linger past the state it described. Returns the
    /// number of rows cleared (0 when none was active). Idempotent.
    pub fn clear_ci_flaky_retrigger_signal(&self, work_item_id: &str) -> Result<usize> {
        let conn = self.connect()?;
        let now = now_string();
        let rows = conn.execute(
            "UPDATE task_blocked_signals
                SET cleared_at = ?2
              WHERE work_item_id = ?1
                AND reason = ?3
                AND cleared_at IS NULL",
            params![work_item_id, now, boss_protocol::BLOCKED_REASON_CI_FLAKY_RETRIGGERED],
        )?;
        Ok(rows)
    }

    /// Mark a `fix`-kind attempt as a "succeeded via rebase only" run —
    /// the worker rebased onto base HEAD, force-pushed, and CI came back
    /// green without any code change. The reconciled-2026-05-17 layered
    /// design call (see project description) keeps this row out of the
    /// per-PR budget: the worker calls
    /// `boss engine ci mark-succeeded-via-rebase <attempt-id>` and the
    /// engine atomically (a) flips `status` to `succeeded`, (b) sets
    /// `consumes_budget = 0` so the post-cycle counter delta is zero,
    /// (c) stamps `failure_reason = 'rebase_only'` as the audit
    /// discriminator (a non-`NULL` value in this column on a
    /// `'succeeded'` row means "did not consume budget"), and (d)
    /// decrements `tasks.ci_attempts_used` by one to undo the
    /// detection-side bump (only when the row was originally
    /// `consumes_budget = 1`; idempotent re-call is a no-op).
    /// Idempotent — `Ok(None)` on a terminal row.
    ///
    /// `head_sha` (when known) is the live head SHA the validation gate
    /// verified green — stamped into `head_sha_after` so the row records
    /// evidence of what was actually checked, mirroring
    /// [`Self::mark_ci_remediation_validated_green`].
    pub fn mark_ci_remediation_succeeded_via_rebase(
        &self,
        attempt_id: &str,
        head_sha: Option<&str>,
    ) -> Result<Option<CiRemediation>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        // Snapshot the row so we know whether to decrement the counter.
        // A second call for the same id finds `status = 'succeeded'` and
        // the WHERE guard misses, so the counter is touched at most once.
        let snapshot = query_ci_remediation(&tx, attempt_id)?;
        let rows = tx.execute(
            "UPDATE ci_remediations
                SET status          = 'succeeded',
                    consumes_budget = 0,
                    head_sha_after  = COALESCE(?3, head_sha_after),
                    failure_reason  = COALESCE(failure_reason, 'rebase_only'),
                    finished_at     = COALESCE(finished_at, ?2)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, now, head_sha],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        if let Some(snap) = snapshot
            && snap.consumes_budget != 0
        {
            tx.execute(
                "UPDATE tasks
                        SET ci_attempts_used = CASE
                                WHEN ci_attempts_used > 0 THEN ci_attempts_used - 1
                                ELSE 0
                            END
                      WHERE id = ?1
                        AND deleted_at IS NULL",
                params![snap.work_item_id],
            )?;
        }
        let updated = query_ci_remediation(&tx, attempt_id)?;
        if let Some(ref row) = updated {
            ci_repair_outcomes::mark_exclusion_in_tx(&tx, attempt_id, CiRepairExclusion::Rebase, row)?;
        }
        tx.commit()?;
        Ok(updated)
    }
}

// The bulk of `effective_ci_budget`, `set_ci_attempt_budget`,
// `ci_attempts_used`, `active_blocked_signals`, and the `rearm_*` signal
// contracts are already covered end-to-end by the sibling external suite
// (`work/tests/ci_remediation_tests.rs`, `work/tests/t16.rs`) — including cases this module
// does not exercise, like `active_blocked_signals`'s `created_at`/`reason`
// ordering and the `deleted_at` guard on the attempts-used writers. This
// module is intentionally narrow: it holds only the unknown-work-item
// fallbacks for those same methods, which none of the external tests cover.
/// The `blocked: merge_conflict` -> `in_review` retire write, on the caller's
/// transaction, recording `actor` as the writer. The engine's merge poller
/// passes `"engine"`; a progression run clearing a signal whose probe is clear
/// passes `"progression"`, so the row reads as that agent's decision.
pub(crate) fn clear_blocked_merge_conflict_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    actor: &str,
) -> Result<Option<Task>> {
    let now = now_string();
    let rows = crate::task_status_audit::execute(
        conn,
        "clear_chore_blocked_merge_conflict",
        actor,
        "UPDATE tasks
            SET status             = 'in_review',
                blocked_reason     = NULL,
                blocked_detail     = NULL,
                blocked_attempt_id = NULL,
                last_status_actor  = ?4,
                updated_at         = ?3
          WHERE id = ?1
            AND status = 'blocked'
            AND blocked_reason = 'merge_conflict'
            AND pr_url = ?2
            AND deleted_at IS NULL",
        params![work_item_id, pr_url, now, actor],
    )?;
    if rows == 0 {
        return Ok(None);
    }
    // The "Merge paused" explanation is deliberately kept here: this runs when a
    // revision is handed the conflict, which is when the card needs the reason.
    // It is cleared where the conflict signal is retired.
    // Mark the matching side-table row(s) cleared so
    // the polymorphic clear dispatch doesn't re-fire on the next
    // probe. Mirrors `clear_chore_blocked_ci_failure`.
    conn.execute(
        "UPDATE task_blocked_signals
            SET cleared_at = ?2
          WHERE work_item_id = ?1
            AND reason = 'merge_conflict'
            AND cleared_at IS NULL",
        params![work_item_id, now],
    )?;
    let updated = query_task(conn, work_item_id)?
        .with_context(|| format!("unknown task after merge_conflict clear: {work_item_id}"))?;
    super::dispatch_helpers::resolve_attention_kind_in_tx(
        conn,
        work_item_id,
        crate::LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND,
    )?;
    super::dispatch_helpers::resolve_attention_kind_in_tx(
        conn,
        work_item_id,
        CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
    )?;
    Ok(Some(updated))
}

/// The `blocked: ci_failure[_exhausted]` -> `in_review` retire write, on the
/// caller's transaction, recording `actor` as the writer (see
/// [`clear_blocked_merge_conflict_in_tx`]). `rearm_only` limits it to the
/// exhausted reason and refuses a parked item.
pub(crate) fn clear_blocked_ci_failure_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    rearm_only: bool,
    actor: &str,
) -> Result<Option<Task>> {
    if rearm_only && crate::parking::is_parked(conn, work_item_id)? {
        return Ok(None);
    }
    let now = now_string();
    let rows = crate::task_status_audit::execute(
        conn,
        "clear_chore_blocked_ci_failure",
        actor,
        "UPDATE tasks
            SET status             = 'in_review',
                blocked_reason     = NULL,
                blocked_attempt_id = NULL,
                blocked_detail     = NULL,
                last_status_actor  = ?5,
                updated_at         = ?3
          WHERE id = ?1
            AND status = 'blocked'
            AND blocked_reason IN ('ci_failure', 'ci_failure_exhausted')
            AND (?4 = 0 OR blocked_reason = 'ci_failure_exhausted')
            AND pr_url = ?2
            AND deleted_at IS NULL",
        params![work_item_id, pr_url, now, rearm_only, actor],
    )?;
    if rows == 0 {
        return Ok(None);
    }
    conn.execute(
        "UPDATE task_blocked_signals
            SET cleared_at = ?2
          WHERE work_item_id = ?1
            AND reason IN ('ci_failure', 'ci_failure_exhausted', 'ci_flaky_retriggered')
            AND cleared_at IS NULL",
        params![work_item_id, now],
    )?;
    let updated = query_task(conn, work_item_id)?
        .with_context(|| format!("unknown task after ci_failure clear: {work_item_id}"))?;
    Ok(Some(updated))
}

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

fn mark_deletion_signoff_with_takeover_in_tx(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn mem_db() -> WorkDb {
        WorkDb::open(PathBuf::from(":memory:")).unwrap()
    }

    /// A retired `verified_requeue` attempt created at `created`, with an
    /// applied `delivered` declaration carrying `enqueued_at` (when given).
    fn retired_requeue(
        db: &WorkDb,
        product_id: &str,
        parent: &str,
        created: i64,
        queue_sha: &str,
        enqueued_at: Option<&str>,
    ) {
        let revision = crate::test_support::create_test_chore(db, product_id.to_owned(), format!("CI fix {queue_sha}"));
        let execution = crate::test_support::create_ready_chore_execution(db, revision.id.clone());
        let attempt = db
            .insert_ci_remediation(crate::CiRemediationInsertInput {
                product_id: product_id.to_owned(),
                work_item_id: parent.to_owned(),
                pr_url: "https://github.com/spinyfin/mono/pull/9".into(),
                pr_number: 9,
                head_branch: "feature".into(),
                head_sha_at_trigger: format!("mq:{}@{queue_sha}", "b".repeat(40)),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: Some(queue_sha.to_owned()),
            })
            .unwrap()
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE ci_remediations SET created_at = ?2, failure_reason = 'verified_requeue', revision_task_id = ?3, requeue_enqueued_at = ?4 WHERE id = ?1",
            params![attempt.id, created.to_string(), revision.id, enqueued_at.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp())],
        )
        .unwrap();
        let mut evidence = boss_protocol::QueueCiEvidence::builder()
            .main_sha("a".repeat(40))
            .verified_head_sha("b".repeat(40))
            .queue_sha(queue_sha)
            .queue_base_sha("d".repeat(40))
            .runs(vec![])
            .build();
        evidence.queue_entry_enqueued_at = enqueued_at.map(str::to_owned);
        let payload = boss_protocol::RunDoneProposalPayload {
            outcome: boss_protocol::RunDoneOutcome::Delivered,
            summary: String::new(),
            question: None,
            queue_ci_evidence: Some(evidence),
            superseded_by: None,
        };
        conn.execute(
            "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
             VALUES (?1, ?2, ?3, 'run_done', ?4, 'k', 'applied', '1')",
            params![
                format!("prop-{}", attempt.id),
                execution.id,
                revision.id,
                serde_json::to_string(&payload).unwrap()
            ],
        )
        .unwrap();
    }

    #[test]
    fn verified_requeue_boundary_follows_enqueued_at_with_creation_fallback_and_max() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let parent = crate::test_support::create_test_chore(&db, product.id.clone(), "Parent");
        let head = "b".repeat(40);
        assert_eq!(db.verified_requeue_boundary(&parent.id, &head).unwrap(), None);
        // No recorded enqueuedAt: fall back to the attempt's creation.
        retired_requeue(&db, &product.id, &parent.id, 1_000, &"c".repeat(40), None);
        assert_eq!(db.verified_requeue_boundary(&parent.id, &head).unwrap(), Some(1_000));
        // A recorded enqueuedAt after creation moves the boundary to it.
        retired_requeue(
            &db,
            &product.id,
            &parent.id,
            1_100,
            &"d".repeat(40),
            Some("1970-01-01T00:30:00Z"),
        );
        assert_eq!(db.verified_requeue_boundary(&parent.id, &head).unwrap(), Some(1_800));
        // The newest boundary across attempts wins; authoritative enqueue
        // times are not raised to a later detection time.
        retired_requeue(
            &db,
            &product.id,
            &parent.id,
            5_000,
            &"e".repeat(40),
            Some("1970-01-01T00:01:00Z"),
        );
        assert_eq!(db.verified_requeue_boundary(&parent.id, &head).unwrap(), Some(1_800));
        assert_eq!(db.verified_requeue_boundary(&parent.id, &"f".repeat(40)).unwrap(), None);
    }

    #[test]
    fn set_ci_attempt_budget_unknown_task_returns_none() {
        let db = mem_db();
        assert!(db.set_ci_attempt_budget("nope", Some(4)).unwrap().is_none());
    }

    #[test]
    fn get_ci_attempts_used_reads_zero_for_unknown_task() {
        let db = mem_db();
        assert_eq!(db.get_ci_attempts_used("nope").unwrap(), 0);
    }

    #[test]
    fn active_blocked_signals_empty_for_untouched_task() {
        let db = mem_db();
        assert!(db.active_blocked_signals("nope").unwrap().is_empty());
    }

    fn blocked_chore_with_pr(db: &WorkDb, name: &str, blocked_reason: &str) -> String {
        let product = crate::test_support::create_test_product_named(db, &format!("Product-{name}"));
        let task = crate::test_support::create_test_chore_manual(db, product.id.clone(), name);
        db.update_work_item(
            &task.id,
            crate::WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some(blocked_reason.into()),
                pr_url: Some(format!("https://github.com/foo/bar/pull/{name}")),
                ..crate::WorkItemPatch::default()
            },
        )
        .unwrap();
        task.id
    }

    /// The `dependency` and `review_feedback` reasons are the intended gap
    /// this list closes: neither has its own candidate list, so without
    /// this one a CONFLICTING or red-CI PR sitting behind either block
    /// would never be re-probed.
    #[test]
    fn list_chores_blocked_other_with_pr_admits_dependency_and_review_feedback() {
        let db = mem_db();
        let dep = blocked_chore_with_pr(&db, "dep-1", "dependency");
        let review = blocked_chore_with_pr(&db, "review-1", "review_feedback");

        let ids: Vec<String> = db
            .list_chores_blocked_other_with_pr()
            .unwrap()
            .into_iter()
            .map(|c| c.work_item_id)
            .collect();
        assert!(ids.contains(&dep), "blocked: dependency must be probed");
        assert!(ids.contains(&review), "blocked: review_feedback must be probed");
    }

    /// `deletion_signoff` is a human-facing sign-off gate, not a remediable
    /// state — admitting it here would let `sweep_one` mint a CI-fix or
    /// queue-rejection revision, or retire/complete the row, for a reason
    /// this list was never meant to reach. Same for an arbitrary free-form
    /// label a human sets on the row.
    #[test]
    fn list_chores_blocked_other_with_pr_excludes_deletion_signoff_and_free_form_reasons() {
        let db = mem_db();
        let signoff = blocked_chore_with_pr(&db, "signoff-1", "deletion_signoff");
        let custom = blocked_chore_with_pr(&db, "custom-1", "some_human_label");

        let ids: Vec<String> = db
            .list_chores_blocked_other_with_pr()
            .unwrap()
            .into_iter()
            .map(|c| c.work_item_id)
            .collect();
        assert!(
            !ids.contains(&signoff),
            "blocked: deletion_signoff must not be swept in"
        );
        assert!(!ids.contains(&custom), "an arbitrary human label must not be swept in");
    }
}
