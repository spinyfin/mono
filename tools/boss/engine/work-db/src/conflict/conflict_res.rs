use crate::spoke_projection::{get_spoke_applied_write_on, insert_spoke_applied_write_on};
use crate::*;

/// The full-worker fallback rung (design's rung 3). Rung 1 (engine-direct
/// mechanical rebase) and rung 0 (deterministic resolvers,
/// `crate::conflict_ladder::attempt_rung0`, live by default as of
/// `RUNG0_APPLY_LIVE`) are both live on the `conflict_watch` path when the
/// `conflict_ladder_mechanical_rebase` feature flag is enabled (its default); rung 2 (the
/// small pre-staged agent) is also live, bounded to a single residual file
/// (the single-residual-file bound for rung 2 is specified in
/// `merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`).
/// Every conflict not resolved by a mechanical rung — or evaluated while the
/// ladder itself is disabled — still falls through to a full worker doing
/// the whole job by hand.
pub(crate) const RUNG_FULL_WORKER: i64 = 3;
/// The deterministic-resolver rung: lockfile regeneration and keep-both
/// resolution with no agent involved.
pub(crate) const RUNG_DETERMINISTIC_RESOLVER: i64 = 0;

/// How long a conflict revision that has no execution yet still counts as
/// queued for its first dispatch.
const UNDISPATCHED_REVISION_GRACE_SECS: i64 = 30 * 60;

#[cfg(test)]
type AfterStalePendingSelectionHook = Box<dyn FnMut(&rusqlite::Transaction<'_>)>;

#[cfg(test)]
thread_local! {
    /// Invoked inside [`WorkDb::retire_stale_pending_conflict_attempts`] after
    /// the eligibility read and before each UPDATE, so tests can stamp liveness
    /// in that window. Taken once per call.
    static AFTER_STALE_PENDING_SELECTION: std::cell::RefCell<Option<AfterStalePendingSelectionHook>> =
        std::cell::RefCell::new(None);
}

/// One candidate row read by
/// [`WorkDb::reconcile_orphaned_conflict_ladder_attempts`]:
/// `(work_item_id, product_id, pr_url, blocked_attempt_id, attempt_status,
/// mechanical_rung_in_flight)`. `attempt_status` is `None` when
/// `blocked_attempt_id` points at a row that no longer exists.
type OrphanedLadderCandidate = (String, String, String, Option<String>, Option<String>, Option<i64>);

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read the unified auto-maintenance opt-out flag for a product.
    /// Defaults to `true` when the column is unset or the product row
    /// is missing — i.e. the opt-out only takes effect when the
    /// operator has explicitly disabled it.
    ///
    /// Used by the conflict-watch (and, in later phases, ci-watch /
    /// auto-rebase) paths to skip auto-remediation for products whose
    /// owner has set `auto_pr_maintenance_enabled = 0`
    /// (`merge-conflict-handling-in-review.md` Q7 / Phase 6 #18).
    pub fn product_auto_pr_maintenance_enabled(&self, product_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let enabled: Option<i64> = conn
            .query_row(
                "SELECT auto_pr_maintenance_enabled FROM products WHERE id = ?1",
                params![product_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(enabled.map(|v| v != 0).unwrap_or(true))
    }

    /// Latest non-terminal `rebase_attempts` row covering the given PR
    /// url, as `(id, status)`. Used by CI-watch so a deferral can name
    /// the attempt. The table ships with the auto-rebase flow; until it
    /// lands this short-circuits to `None`.
    pub fn active_rebase_attempt_for_pr(&self, pr_url: &str) -> Result<Option<(String, String)>> {
        let conn = self.connect()?;
        if !table_exists(&conn, "rebase_attempts")? {
            return Ok(None);
        }
        conn.query_row(
            "SELECT id, status FROM rebase_attempts
              WHERE dependent_pr_url = ?1
                AND status IN ('pending', 'running', 'escalated')
              ORDER BY id DESC
              LIMIT 1",
            params![pr_url],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
    }

    /// True iff there's a non-terminal `rebase_attempts` row covering
    /// the given PR url. Used by `conflict_watch::on_conflict_detected`
    /// to defer when the `auto-rebase-stacked-prs` flow already owns
    /// the slot (design Q7).
    ///
    /// The `rebase_attempts` table ships with that flow, not this one.
    /// Until it lands, this method short-circuits to `false` so the
    /// dispatch site reads identically before and after auto-rebase
    /// is wired up.
    pub fn has_active_rebase_attempt_for_pr(&self, pr_url: &str) -> Result<bool> {
        Ok(self.active_rebase_attempt_for_pr(pr_url)?.is_some())
    }

    /// A revision that is genuinely running or queued owns resolution for its
    /// PR even if its attempt ended when it is a dedicated conflict revision.
    /// Absorbing normal revisions own only pending or running attempts.
    /// This is independent of task status (a `blocked`
    /// task can still own a running execution). A revision whose executions
    /// have all finished does not: counting it would suppress conflict
    /// handling for the PR indefinitely.
    pub fn has_live_conflict_revision_for_pr(&self, pr_url: &str) -> Result<bool> {
        let revisions: Vec<String> = {
            let conn = self.connect()?;
            let mut stmt = conn.prepare(
                "SELECT DISTINCT cr.revision_task_id FROM conflict_resolutions cr
                 JOIN tasks t ON t.id = cr.revision_task_id
                 WHERE cr.pr_url = ?1 AND cr.revision_task_id IS NOT NULL
                   AND (cr.status IN ('pending', 'running') OR t.created_via LIKE 'merge-conflict:%')",
            )?;
            stmt.query_map(params![pr_url], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for revision in revisions {
            if self.is_conflict_revision_running_or_queued(&revision)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Return the earliest live pending or running non-conflict revision on
    /// `work_item_id`'s PR chain, if any, so merge-conflict detection can hand
    /// conflict resolution to that revision instead of minting a separate
    /// `merge-conflict:*` revision.
    ///
    /// Running writers (`claimed` / `running` / `waiting_human`) take precedence
    /// over queued writers; ties break by `created_at ASC, id ASC` (FIFO order).
    /// Excludes `merge-conflict:*` revisions (already handled by
    /// [`Self::has_live_conflict_revision_for_pr`]) and unstarted `autostart = 0`
    /// draft revisions with no queued execution.
    pub fn absorbable_revision_for_work_item(&self, work_item_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let root_id = crate::chain_helpers::chain_root(&conn, work_item_id)?;
        let member_ids = crate::chain_helpers::collect_chain_revision_ids(&conn, &root_id)?;
        let mut candidates: Vec<(bool, String, String)> = Vec::new();
        for rev_id in member_ids {
            let Some(task) = query_task(&conn, &rev_id)? else {
                continue;
            };
            if task.created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX) {
                continue;
            }
            let Some(started) = absorbable_revision_state_on(&conn, &task)? else {
                continue;
            };
            candidates.push((started, task.created_at, rev_id));
        }
        candidates.sort_by(|a, b| (!a.0, &a.1, &a.2).cmp(&(!b.0, &b.1, &b.2)));
        Ok(candidates.into_iter().next().map(|(_, _, id)| id))
    }

    /// Return the most recent live writer execution id (`claimed` / `running` /
    /// `waiting_human`) for `work_item_id`, if any. Used when conflict detection
    /// absorbs a new conflict into an already-running revision so the engine can
    /// deliver a mid-run rebase notice to that live worker session.
    pub fn live_writer_execution_id(&self, work_item_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!(
                "SELECT id FROM work_executions
                  WHERE work_item_id = ?1
                    AND {WRITER_EXECUTION_KIND_SQL}
                    AND status IN ('claimed', 'running', 'waiting_human')
                  ORDER BY created_at DESC, id DESC
                  LIMIT 1"
            ),
            params![work_item_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Is this conflict-resolution revision genuinely being, or about to be,
    /// worked? Checked in order:
    ///   1. The task row must exist and not be soft-deleted.
    ///   2. An execution a worker has started (claimed, running, waiting on
    ///      a human, review or merge) means a worker may be writing to the PR
    ///      branch, so the revision is live whatever the task `status` says
    ///      (a `blocked` task can still own a running execution).
    ///   3. A `blocked` revision parked on an architectural-mismatch question
    ///      — open, or dismissed without an answer — is still the attempt's
    ///      live fix vehicle. Dismissal applies none of the answer's effects,
    ///      so the poller must not supersede it or mint a competitor.
    ///   4. For a `todo`/`active` task, a still-queued execution (queued,
    ///      ready, waiting on a dependency) is live too, as is a task that has
    ///      never been dispatched and was created within a short grace
    ///      window. A queued execution behind a `blocked` task is not: no
    ///      worker will be dispatched for it. A task whose executions are all
    ///      terminal is dead: the task `status` survives a worker death or
    ///      engine restart, so it is not trusted on its own.
    pub fn is_conflict_revision_running_or_queued(&self, revision_task_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        is_conflict_revision_running_or_queued_on(&conn, revision_task_id)
    }

    /// Insert a `conflict_resolutions` row with `status='pending'`
    /// alongside a `tasks.blocked_attempt_id` pointer to the new
    /// attempt id. `(work_item_id, base_sha_at_trigger, head_sha_before)`
    /// is the idempotency key — a second probe for the same triple
    /// finds the row already pending and returns `Ok(None)` (caller
    /// reads the existing row via [`Self::active_conflict_resolution_for_work_item`]).
    /// `head_sha_before` is included because `base_sha_at_trigger` mirrors
    /// GitHub's PR `baseRefOid`, which is fixed at PR-open time and does
    /// not track `main` moving under an in-review PR — keying on it alone
    /// would make every re-arm past a stale `succeeded` attempt collide
    /// forever (PR #1874).
    ///
    /// Phase 3 of the merge-conflict design (Q4). The caller is
    /// `conflict_watch::on_conflict_detected` after the parent
    /// `tasks` row is already flipped to `blocked: merge_conflict`.
    ///
    /// Churn guard (Phase 6 #16, design Q6): if the work item has
    /// already produced ≥ [`CHURN_GUARD_THRESHOLD`] conflict_resolutions
    /// rows in the trailing [`CHURN_GUARD_WINDOW_SECS`], the new row is
    /// inserted in `status='abandoned'` with
    /// `failure_reason='churn_threshold_exceeded'` so the dispatcher
    /// skips it and the parent stays `blocked` for human attention.
    pub fn insert_conflict_resolution(
        &self,
        input: ConflictResolutionInsertInput,
    ) -> Result<Option<ConflictResolution>> {
        self.insert_conflict_resolution_with_source(input, "review_watch")
    }

    /// Insert a `conflict_resolutions` row with an explicit `event_source`.
    ///
    /// Rows tagged [`CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE`] represent a
    /// behind-base rebase triggered by a Merge click on a CI-blocked card
    /// rather than a detected merge conflict: they are excluded from the
    /// conflict churn guard count (and do not trip it) unless promoted to
    /// `review_watch` after hitting an actual conflict.
    pub fn insert_conflict_resolution_with_source(
        &self,
        input: ConflictResolutionInsertInput,
        event_source: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id = next_id("crz");
        let now = now_string();
        let is_ci_merge_rebase = event_source == CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE;

        // Count the trailing-1h attempts for this work item; if we've
        // already crossed the churn threshold, the new row is
        // pre-abandoned. The count is computed in the same transaction
        // as the insert so two concurrent probes can't both squeak past
        // the bar.
        let now_secs: i64 = now.parse().unwrap_or(0);
        let cutoff_secs = now_secs - CHURN_GUARD_WINDOW_SECS;
        // Excludes `event_source = 'speculative_predicted'` rows (telemetry-only
        // observations from the Layer 4 speculative-rebase sweep) and
        // `event_source = 'ci_merge_rebase'` rows (behind-base rebases for
        // Merge clicks on CI-blocked cards, not merge conflicts). Neither
        // should eat into the churn budget that gates *real* conflict-resolution
        // cycles. Deferral records are excluded for the same reason: a
        // `deferred` row, open or ended, records a conflict nobody tried to
        // resolve. So is a queue-eviction attempt whose revision could not be
        // created for a transient reason (`revision_create_transient`): no fix was attempted, and
        // counting infrastructure retries would exhaust the budget before
        // the first real attempt. Restart-orphaned inline attempts likewise
        // did not finish a resolution and must not spend the retry budget.
        let reset_watermark =
            crate::conflict_resume::human_conflict_churn_reset_watermark_on(&tx, &input.work_item_id)?;
        let (reset_created_at, reset_rowid) = reset_watermark.map_or((0, 0), |w| (w.created_at, w.rowid));
        let churn_tripped = if is_ci_merge_rebase {
            false
        } else {
            let recent_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM conflict_resolutions
                  WHERE work_item_id = ?1
                    AND CAST(created_at AS INTEGER) >= ?2
                    AND (CAST(created_at AS INTEGER) > ?6
                         OR (CAST(created_at AS INTEGER) = ?6 AND rowid > ?7))
                    AND event_source NOT IN ('speculative_predicted', ?3)
                    AND status != 'deferred'
                    AND deferral_end_reason IS NULL
                    AND NOT (status = 'abandoned' AND failure_reason IS ?8)
                    AND NOT (event_source = ?4
                             AND status = 'abandoned'
                             AND failure_reason LIKE ?5 || '%')",
                params![
                    input.work_item_id,
                    cutoff_secs,
                    CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
                    CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION,
                    crate::REVISION_CREATE_TRANSIENT_REASON,
                    reset_created_at,
                    reset_rowid,
                    CONFLICT_RESTART_ORPHAN_REASON,
                ],
                |row| row.get(0),
            )?;
            let tripped = recent_count >= CHURN_GUARD_THRESHOLD;
            if tripped {
                tracing::warn!(
                    work_item_id = %input.work_item_id,
                    pr_url = %input.pr_url,
                    attempt_id = %id,
                    failure_reason = CHURN_GUARD_REASON,
                    recent_attempts = recent_count,
                    churn_guard_threshold = CHURN_GUARD_THRESHOLD,
                    churn_guard_window_secs = CHURN_GUARD_WINDOW_SECS,
                    human_resume_reset_created_at = reset_created_at,
                    human_resume_reset_rowid = reset_rowid,
                    "conflict_resolutions: pre-abandoning conflict attempt because repeated-attempt churn limit (churn_threshold_exceeded) was reached",
                );
            }
            tripped
        };
        let (status, failure_reason, finished_at): (&str, Option<&str>, Option<&str>) = if churn_tripped {
            ("abandoned", Some(CHURN_GUARD_REASON), Some(now.as_str()))
        } else {
            ("pending", None, None)
        };

        let rows = tx.execute(
            "INSERT OR IGNORE INTO conflict_resolutions
                (id, product_id, work_item_id, pr_url, pr_number,
                 head_branch, base_branch, base_sha_at_trigger, observed_base_sha,
                 head_sha_before, status, failure_reason, created_at, finished_at, event_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                id,
                input.product_id,
                input.work_item_id,
                input.pr_url,
                input.pr_number,
                input.head_branch,
                input.base_branch,
                input.base_sha_at_trigger,
                input.head_sha_before,
                status,
                failure_reason,
                now,
                finished_at,
                event_source,
            ],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        // A newer *live* attempt for the work item supersedes older `pending`
        // ones that never spawned a fix vehicle. A `pending` row that outlives
        // its successor is never retired by anything else, and a later UNIQUE
        // collision on re-detection would adopt it as the live attempt, so
        // retire it here, in the same transaction as the insert. The key's
        // base sha is NULLed (see `abandon_conflict_resolution_for_supersede`)
        // so the stale row cannot collide with a future insert either.
        // Skipped when the churn guard pre-abandoned the new row (it supersedes
        // nothing), for `ci_merge_rebase` rows, and for rows with a
        // `revision_task_id`: an in-flight revision must be closed alongside
        // its attempt by the caller's supersede path, not orphaned here.
        // `running` rows are left alone: they hold a lease on a real worker.
        if !churn_tripped && !is_ci_merge_rebase {
            retire_superseded_pending_conflict_attempts_in_tx(&tx, &input.work_item_id, &id, &now)?;
        }
        // Live attempts point the card at ongoing work. A churn stop is
        // stamped with its full explanation by surface_conflict_stop below.
        if !churn_tripped && !is_ci_merge_rebase {
            tx.execute(
                "UPDATE tasks
                    SET blocked_attempt_id = ?2,
                        updated_at         = ?3
                  WHERE id = ?1
                    AND status = 'blocked'
                    AND blocked_reason = 'merge_conflict'
                    AND deleted_at IS NULL",
                params![input.work_item_id, id, now],
            )?;
        }
        if churn_tripped {
            crate::merge_conflict_merging::stop(
                &tx,
                &input.work_item_id,
                crate::merge_conflict_merging::CHURN_STOPPED_REASON,
            )?;
        } else {
            let merging: bool = tx
                .query_row(
                    "SELECT merge_queue_state = 'resolving_conflicts' FROM tasks WHERE id = ?1",
                    [&input.work_item_id],
                    |row| Ok(row.get::<_, Option<bool>>(0)?.unwrap_or(false)),
                )
                .optional()?
                .unwrap_or(false);
            if merging {
                crate::merge_conflict_merging::start(&tx, &input.work_item_id, &input.pr_url, &input.base_branch)?;
            }
        }
        let inserted = query_conflict_resolution(&tx, &id)?
            .with_context(|| format!("unknown conflict_resolution after insert: {id}"))?;
        if churn_tripped {
            conflict_stop::surface_conflict_stop(&tx, &id)?;
        }
        tx.commit()?;
        Ok(Some(inserted))
    }

    /// Record `attempt_id` as the `blocked_attempt_id` of a work item that is
    /// `blocked: merge_conflict`, the same stamp [`Self::insert_conflict_resolution`]
    /// applies to a freshly inserted attempt. Used when the caller reuses an
    /// existing live attempt instead of inserting one, so the retire path can
    /// later match the block to its attempt. Only a `pending`/`running`
    /// attempt of this same work item is recorded. Returns `true` when the
    /// task row was updated.
    pub fn record_blocked_conflict_attempt(&self, work_item_id: &str, attempt_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let rows = conn.execute(
            "UPDATE tasks
                SET blocked_attempt_id = ?2,
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'blocked'
                AND blocked_reason = 'merge_conflict'
                AND deleted_at IS NULL
                AND blocked_attempt_id IS NOT ?2
                AND EXISTS (SELECT 1 FROM conflict_resolutions
                             WHERE id = ?2
                               AND work_item_id = ?1
                               AND status IN ('pending', 'running'))",
            params![work_item_id, attempt_id, now_string()],
        )?;
        Ok(rows > 0)
    }

    /// Fetch a single attempt row by id. `Ok(None)` if the row is
    /// missing.
    pub fn get_conflict_resolution(&self, attempt_id: &str) -> Result<Option<ConflictResolution>> {
        let conn = self.connect()?;
        query_conflict_resolution(&conn, attempt_id)
    }

    /// Most recent `conflict_resolutions` row for `work_item_id`,
    /// regardless of status. Used by the stale-base re-arm path in
    /// `conflict_watch::on_conflict_detected` to check whether the
    /// previous attempt ended in `succeeded` (eligible for re-arm when
    /// the PR is still CONFLICTING), `failed` with
    /// `lockfile_regeneration_failed` (eligible once the PR head
    /// moves), or another terminal status (the churn guard or a
    /// human owns the retry).
    ///
    /// Returns `None` when no attempt has ever been recorded for this
    /// work item.
    pub fn latest_conflict_resolution_for_work_item(&self, work_item_id: &str) -> Result<Option<ConflictResolution>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {CONFLICT_RESOLUTION_COLUMNS}
             FROM conflict_resolutions
             WHERE work_item_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        ))?;
        let mut rows = stmt.query_map([work_item_id], map_conflict_resolution)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Latest non-terminal attempt for `work_item_id`. Used by the
    /// conflict-detection path to detect "an attempt is already in
    /// flight" and by the worker prompt composer to find the row to
    /// embed the diagnosis from.
    pub fn active_conflict_resolution_for_work_item(&self, work_item_id: &str) -> Result<Option<ConflictResolution>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {CONFLICT_RESOLUTION_COLUMNS}
             FROM conflict_resolutions
             WHERE work_item_id = ?1
               AND status IN ('pending', 'running')
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        ))?;
        let mut rows = stmt.query_map([work_item_id], map_conflict_resolution)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Non-terminal conflict attempts for `work_item_id`, newest first.
    /// CI-watch uses the full list so an older live writer is not hidden
    /// by a newer pending row whose revision is already dead.
    pub fn active_conflict_resolutions_for_work_item(&self, work_item_id: &str) -> Result<Vec<ConflictResolution>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {CONFLICT_RESOLUTION_COLUMNS}
             FROM conflict_resolutions
             WHERE work_item_id = ?1
               AND status IN ('pending', 'running')
             ORDER BY created_at DESC, id DESC",
        ))?;
        let rows = stmt.query_map([work_item_id], map_conflict_resolution)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// True when this attempt still owns a worker or an in-flight mechanical
    /// rung. A bare `pending` row with no revision and no ladder marker is
    /// not live: it must not pre-empt CI on a mergeable PR.
    pub fn conflict_attempt_holds_live_worker(&self, attempt: &ConflictResolution) -> Result<bool> {
        if attempt.status == "running" || attempt.mechanical_rung_in_flight.is_some() {
            return Ok(true);
        }
        match attempt.revision_task_id.as_deref() {
            Some(revision) => self.is_conflict_revision_running_or_queued(revision),
            None => Ok(false),
        }
    }

    /// Abandon `pending` conflict attempts that are no longer live: a later
    /// attempt for the same work item has reached a terminal state, or the
    /// PR is mergeable and no worker is running them. Leaves `running`
    /// rows, in-flight mechanical rungs, and pending attempts whose linked
    /// revision is still running or queued. A pending row whose revision is
    /// already dead is retired — that is an orphan-sweep leftover, not a
    /// live writer. Used by the merge poller on unblocked rows (the
    /// blocked-row retire path does not run for them) and by CI-watch so
    /// a leftover pending row cannot suppress a CI-fix revision. Eligibility
    /// and the UPDATE run in one immediate transaction. Revision liveness is
    /// checked on that transaction; the UPDATE requires `pending`, no
    /// in-flight mechanical rung, and `revision_task_id` still equal to the
    /// value that was read, so a row that becomes live after it is listed
    /// is not abandoned. Returns how many rows were abandoned.
    pub fn retire_stale_pending_conflict_attempts(&self, work_item_id: &str, pr_is_mergeable: bool) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        #[cfg(test)]
        let after_selection = AFTER_STALE_PENDING_SELECTION.with(|cell| cell.borrow_mut().take());
        let pending = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {CONFLICT_RESOLUTION_COLUMNS}
                 FROM conflict_resolutions
                 WHERE work_item_id = ?1
                   AND status = 'pending'"
            ))?;
            let rows = stmt.query_map(params![work_item_id], map_conflict_resolution)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        #[cfg(test)]
        if let Some(mut hook) = after_selection {
            hook(&tx);
        }
        let mut retired = 0;
        for attempt in pending {
            if attempt.event_source == "speculative_predicted" {
                continue;
            }
            // An in-flight mechanical rung is a live branch writer. A linked
            // revision is live only while it is running or queued; a dead
            // revision must not keep the row around. The UPDATE repeats the
            // mechanical-rung and revision-id predicates so a row that
            // becomes live after this read is not abandoned.
            if attempt.mechanical_rung_in_flight.is_some() {
                continue;
            }
            if let Some(revision) = attempt.revision_task_id.as_deref()
                && is_conflict_revision_running_or_queued_on(&tx, revision)?
            {
                continue;
            }
            let superseded = later_terminal_conflict_attempt_exists_on(&tx, &attempt)?;
            let reason = if superseded {
                "superseded_by_newer_attempt"
            } else if pr_is_mergeable {
                "pr_mergeable_attempt_stale"
            } else {
                continue;
            };
            let rows = tx.execute(
                "UPDATE conflict_resolutions
                    SET status              = 'abandoned',
                        failure_reason      = ?2,
                        base_sha_at_trigger = NULL,
                        finished_at         = COALESCE(finished_at, ?3)
                  WHERE id = ?1
                    AND status = 'pending'
                    AND mechanical_rung_in_flight IS NULL
                    AND revision_task_id IS ?4",
                params![attempt.id, reason, now, attempt.revision_task_id.as_deref()],
            )?;
            if rows > 0 {
                retired += 1;
                tracing::info!(
                    work_item_id,
                    attempt_id = %attempt.id,
                    reason,
                    "conflict_resolutions: retired a stale pending attempt",
                );
            }
        }
        tx.commit()?;
        Ok(retired)
    }

    /// Install a one-shot hook that runs after this connection lists pending
    /// rows and before it applies the stale-pending UPDATE. Tests use it to
    /// stamp liveness in that window; production never sets it.
    #[cfg(test)]
    pub fn set_after_stale_pending_selection_hook(&self, hook: impl FnMut(&rusqlite::Transaction<'_>) + 'static) {
        AFTER_STALE_PENDING_SELECTION.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(hook));
        });
    }

    /// Store the engine-collected diagnosis JSON on a pending attempt,
    /// and derive `conflict_class` (Layer 0 telemetry) from the
    /// diagnosis's conflicted-file paths in the same update. A
    /// diagnosis that fails to parse (the `error` path in
    /// `ConflictDiagnosis`) leaves `conflict_class` untouched rather
    /// than failing the whole write — the diagnosis JSON is still
    /// useful even when it can't be classified. Idempotent — calling
    /// twice overwrites. Returns the updated row; `Ok(None)` when the
    /// id is missing.
    pub fn set_conflict_resolution_diagnosis(
        &self,
        attempt_id: &str,
        diagnosis_json: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let conflict_class = serde_json::from_str::<boss_conflict_diagnosis::ConflictDiagnosis>(diagnosis_json)
            .ok()
            .map(|diagnosis| {
                let paths: Vec<String> = diagnosis.files.into_iter().map(|f| f.path).collect();
                boss_conflict_diagnosis::classify_conflict_class(&paths).to_owned()
            });
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET conflict_diagnosis = ?2,
                    conflict_class     = COALESCE(?3, conflict_class)
              WHERE id = ?1",
            params![attempt_id, diagnosis_json, conflict_class],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Stamp the soft-FK from a `conflict_resolutions` trigger-ledger row
    /// to the `kind=revision` task the merge-conflict producer spawned
    /// (design Q2 reverse link / Phase 3 cutover). Set by
    /// `conflict_watch::on_conflict_detected` immediately after
    /// `create_revision` succeeds. Idempotent — a second call with the
    /// same id overwrites; `Ok(None)` when the attempt id is unknown.
    ///
    /// Once set, this row is owned by the revision substrate: the dormant
    /// `conflict_resolution` backfill/rescue paths skip it (their queries
    /// filter `revision_task_id IS NULL`), so the old execution kind is
    /// never re-dispatched for a revision-backed attempt.
    pub fn set_conflict_resolution_revision_task_id(
        &self,
        attempt_id: &str,
        revision_task_id: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET revision_task_id = ?2
              WHERE id = ?1",
            params![attempt_id, revision_task_id],
        )?;
        if rows > 0
            && let Some(attempt) = query_conflict_resolution(&tx, attempt_id)?
        {
            let standing: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active')",
                params![attempt.work_item_id, attempt.pr_url],
                |row| row.get(0),
            )?;
            // A standing request includes the automatic conflict fix. Preserve
            // its progress and confirmed revisions when that fix needs a worker.
            if standing {
                let reason = "Conflict resolution needs a revision";
                let disarm_queued = tx.execute(
                    "UPDATE github_merge_intents SET status = ?3
                     WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
                    params![
                        attempt.work_item_id,
                        attempt.pr_url,
                        crate::merge_conflict_merging::DISARM_PENDING
                    ],
                )? > 0;
                if disarm_queued {
                    // Stop the armed attempt without clearing the live request's
                    // resolving projection or its confirmation snapshot.
                    tx.execute(
                        "UPDATE tasks SET merge_queue_detail = json_set(merge_queue_detail, '$.disarm_reason', ?2)
                         WHERE id = ?1 AND json_valid(merge_queue_detail)",
                        params![attempt.work_item_id, reason],
                    )?;
                    crate::merge_conflict_merging::trace_attempt_stopped(&tx, &attempt.work_item_id, reason, true)?;
                }
            } else {
                crate::merge_conflict_merging::stop(
                    &tx,
                    &attempt.work_item_id,
                    crate::merge_conflict_merging::HANDED_OFF_TO_REVISION_REASON,
                )?;
            }
        }
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Flip a `pending` attempt to `running` and stamp the lease
    /// triple (`cube_lease_id`, `cube_workspace_id`, `worker_id`) the
    /// coordinator just acquired. Idempotent — a second call with the
    /// same triple is a no-op. Returns the updated row.
    pub fn mark_conflict_resolution_running(
        &self,
        attempt_id: &str,
        cube_lease_id: &str,
        cube_workspace_id: &str,
        worker_id: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET status            = 'running',
                    cube_lease_id     = ?2,
                    cube_workspace_id = ?3,
                    worker_id         = ?4,
                    started_at        = COALESCE(started_at, ?5)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, cube_lease_id, cube_workspace_id, worker_id, now],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Worker-visible terminal transition: flip an attempt to
    /// `failed` with a reason. The Boss-tier `boss engine conflicts
    /// mark-failed` CLI lands here. `Ok(None)` when the id is unknown
    /// or already terminal.
    ///
    /// The companion success path is part of the auto-retire flow
    /// elsewhere; this method intentionally only handles the failure
    /// signal a worker emits when it hits a stop condition.
    ///
    /// Clears `resolved_by_rung` back to `NULL`: rung 2's up-front stamp
    /// (see [`Self::stamp_conflict_resolution_rung`]) records the rung that
    /// is *attempting* the resolution, not one that has resolved anything
    /// yet. A `failed` attempt was never resolved by any rung, so leaving a
    /// premature stamp on it would over-count rung 2 in telemetry that
    /// reads `resolved_by_rung` without also filtering `status =
    /// 'succeeded'`. This matches rung 1's convention, which only ever
    /// stamps a rung on the succeeded transition.
    pub fn mark_conflict_resolution_failed(
        &self,
        attempt_id: &str,
        reason: &str,
    ) -> Result<Option<ConflictResolution>> {
        self.mark_conflict_resolution_failed_applied(attempt_id, reason, None)
    }

    /// [`Self::mark_conflict_resolution_failed`] that also records a spoke
    /// submission's result in the same transaction, so a crash cannot leave
    /// the attempt failed with no result row.
    pub fn mark_conflict_resolution_failed_applied(
        &self,
        attempt_id: &str,
        reason: &str,
        application: Option<crate::SpokeWriteApplication<'_>>,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET status           = 'failed',
                    failure_reason   = ?2,
                    finished_at      = COALESCE(finished_at, ?3),
                    resolved_by_rung = NULL
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, reason, now],
        )?;
        if rows > 0 {
            crate::spoke_projection::record_application_on(&tx, application)?;
            if let Some(updated) = query_conflict_resolution(&tx, attempt_id)? {
                retire_superseded_pending_conflict_attempts_in_tx(&tx, &updated.work_item_id, attempt_id, &now)?;
            }
            conflict_stop::surface_conflict_stop(&tx, attempt_id)?;
        }
        if rows > 0
            && let Some(attempt) = query_conflict_resolution(&tx, attempt_id)?
        {
            crate::merge_conflict_merging::stop(&tx, &attempt.work_item_id, reason)?;
        }
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Auto-retire transition: flip an attempt from `pending` or `running`
    /// to `succeeded`, stamping `head_sha_after` if known and a fresh
    /// `finished_at`. Idempotent — a second call with the row already
    /// terminal returns `Ok(None)` and writes nothing. Phase 4 / design
    /// Q5: invoked by the merge poller's `on_resolved` path when
    /// GitHub reports the PR mergeable again.  Accepting `pending` covers
    /// the case where the PR becomes clean again before the worker starts.
    pub fn mark_conflict_resolution_succeeded(
        &self,
        attempt_id: &str,
        head_sha_after: Option<&str>,
    ) -> Result<Option<ConflictResolution>> {
        self.mark_conflict_resolution_succeeded_at_rung(attempt_id, head_sha_after, RUNG_FULL_WORKER)
    }

    /// Auto-retire an attempt at a specific escalation-ladder rung (design's
    /// rungs 0–3). Identical to [`Self::mark_conflict_resolution_succeeded`]
    /// but records `resolved_by_rung = rung` for a resolution the engine
    /// produced without the full-worker path — the rung-1 engine-direct
    /// mechanical rebase passes `1`, deterministic resolvers (rung 0)
    /// pass `0`. `resolved_by_rung` is `COALESCE`d so a rung already stamped
    /// on the row (e.g. by the harness before the poller's retire) wins over
    /// a later default.
    pub fn mark_conflict_resolution_succeeded_at_rung(
        &self,
        attempt_id: &str,
        head_sha_after: Option<&str>,
        rung: i64,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let updated = mark_conflict_resolution_succeeded_at_rung_in_tx(&tx, attempt_id, head_sha_after, rung)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Close the revision task a conflict-resolution or CI-fix attempt
    /// spawned, so a retired `conflict_resolutions` / `ci_remediations` row
    /// never leaves a stale `todo`/`active`/`blocked` revision behind it.
    /// Without this, the parent's "in revision" badge (driven by
    /// [`find_latest_active_revision_in_chain`]'s "status != done" rule)
    /// persists until the chain root's PR *actually* merges — the only
    /// other point a stale revision gets closed
    /// ([`block_pending_revisions_on_parent_close`]) — which can be long
    /// after the attempt that spawned it retired, or, if the revision task
    /// never advances on its own, permanently.
    ///
    /// Callers reach this from two kinds of terminal transition on the
    /// spawning attempt, both meaning the same thing to the revision: its
    /// job is done and it should vanish from the board rather than
    /// accumulate.
    /// * **Resolved** — the conflict cleared / CI went green
    ///   (`conflict_watch::on_resolved`, `ci_watch::on_ci_resolved`).
    /// * **Superseded** — a fresh detection cycle is about to (or just did)
    ///   file a new attempt for the same PR before the old one finished
    ///   (`conflict_watch::supersede_if_stale`,
    ///   `conflict_watch::supersede_stale_ci_remediation`,
    ///   `ci_watch::on_ci_in_flight_supersedes_failure`) — the prior row is
    ///   moot the moment a newer one takes its place; only the current
    ///   attempt's revision should survive.
    ///
    /// Every revision this retire path can reach was spawned with
    /// `created_via` = `CREATED_VIA_MERGE_CONFLICT_PREFIX…` or
    /// `CREATED_VIA_CI_FIX_PREFIX…` (`maybe_spawn_conflict_revision` /
    /// `maybe_spawn_ci_revision`) — i.e. [`is_moot_revision_kind`] by
    /// construction: a conflicting/CI-failing PR cannot merge while it
    /// stands, so by the time the attempt retires (however it retires) the
    /// revision's job, if any, was already done. This mirrors
    /// [`resolve_revision_on_parent_close`]'s moot branch, just triggered by
    /// "the spawning attempt retired" instead of "the parent PR merged".
    ///
    /// A no-op (`Ok(None)`) when:
    /// - the task can't be found, or
    /// - it is already terminal (`done`/`archived`), or is `in_review`
    ///   with delivery evidence or without failed conflict-repair evidence
    ///   (its commit will ride the eventual merge via
    ///   [`flip_in_review_revisions_to_done`] instead), or
    /// - a worker is still genuinely driving it (a `running` /
    ///   `waiting_human` execution) — closing the row out from under a
    ///   live worker is not this function's job; that execution's own
    ///   on-Stop completion advances the task normally when the worker's
    ///   turn ends.
    pub fn close_moot_revision_task(
        &self,
        revision_task_id: &str,
        provenance: ArchiveProvenance<'_>,
    ) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let updated = close_moot_revision_task_in_tx(&tx, &mut pending, revision_task_id, provenance, "engine")?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(updated)
    }

    /// Ids of engine-created CI-fix revisions of `work_item_id` that are
    /// still open (`todo`/`active`/`blocked`) although the `ci_remediations`
    /// attempt that spawned them has already ended (any status other than
    /// `pending`/`running`: `failed`, `abandoned`, `retriggered`, `succeeded`).
    ///
    /// `ci_watch::on_ci_resolved` only sees the *active* attempt, so a
    /// revision whose attempt ended first (the reconciler parks it as
    /// `blocked: spawning_attempt_retired_unsuccessfully`) is never closed
    /// when CI later goes green. Callers feed these ids to
    /// [`Self::close_moot_revision_task`].
    ///
    /// Provenance is double-checked on the revision itself
    /// (`created_via LIKE 'ci-fix:%'`), so a human-filed revision is never
    /// returned. Queue-side attempts (`merge_queue_rebounce`,
    /// `trunk_queue_eviction`) are included once the attempt has ended: the
    /// revision is then a stranded writer, and a green PR head means it is
    /// moot even if the original failure lived on a synthetic queue commit.
    pub fn open_ci_fix_revisions_of_ended_attempts(&self, work_item_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        open_revisions_of_ended_attempts(&conn, "ci_remediations", CREATED_VIA_CI_FIX_PREFIX, "", work_item_id)
    }

    /// Merge-conflict counterpart of
    /// [`Self::open_ci_fix_revisions_of_ended_attempts`]: open
    /// `merge-conflict:` revisions of `work_item_id` whose
    /// `conflict_resolutions` attempt has ended. Includes `in_review` rows
    /// whose implementation runs all ended unsuccessfully without publishing.
    pub fn open_conflict_revisions_of_ended_attempts(&self, work_item_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        open_revisions_of_ended_attempts(
            &conn,
            "conflict_resolutions",
            CREATED_VIA_MERGE_CONFLICT_PREFIX,
            "",
            work_item_id,
        )
    }

    /// Open `merge-conflict:` revisions of `work_item_id` whose spawning
    /// `conflict_resolutions` attempt was already superseded (`abandoned` with
    /// `superseded_stale_head` or `superseded_by_newer_attempt`). Used on
    /// conflicting-PR sweeps to catch revisions whose worker was still draining
    /// when `close_superseded_moot_revision` first ran.
    pub fn open_superseded_conflict_revisions(&self, work_item_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        open_revisions_of_ended_attempts(
            &conn,
            "conflict_resolutions",
            CREATED_VIA_MERGE_CONFLICT_PREFIX,
            "AND a.status = 'abandoned' AND a.failure_reason IN ('superseded_stale_head', 'superseded_by_newer_attempt')",
            work_item_id,
        )
    }

    /// Stamp `resolved_by_rung` on a still-live attempt *before* the
    /// resolution has actually completed — used by the escalation-ladder
    /// harness when it hands the conflict to a rung-2 small focused
    /// agent, so that whichever path later calls
    /// [`Self::mark_conflict_resolution_succeeded`] (which defaults to rung
    /// 3, the full-worker rung) finds `resolved_by_rung` already set and
    /// the `COALESCE` in that method preserves `2` instead of overwriting
    /// it. Does not touch `status` — the attempt stays `pending`/`running`
    /// until the spawned revision actually finishes. Idempotent no-op
    /// (`Ok(None)`) once the row is terminal.
    ///
    /// This early stamp is provisional, not a claim of success:
    /// [`Self::mark_conflict_resolution_failed`] and
    /// [`Self::mark_conflict_resolution_abandoned`] both clear
    /// `resolved_by_rung` back to `NULL` on their terminal transition, so a
    /// rung-2 attempt that never actually resolves the conflict never ends
    /// up mislabeled `resolved_by_rung = 2` — only `succeeded` rows carry a
    /// rung stamp, matching rung 1's convention.
    pub fn stamp_conflict_resolution_rung(&self, attempt_id: &str, rung: i64) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET resolved_by_rung = COALESCE(resolved_by_rung, ?2)
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, rung],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Persist that a **mechanical** escalation-ladder rung (0 =
    /// deterministic resolvers, 1 = engine-direct rebase) is now in flight
    /// for this attempt, stamping the leased `cube_lease_id` /
    /// `cube_workspace_id` alongside the rung marker. The mechanical rungs
    /// (`crate::conflict_ladder`) run *inline* in the engine process with no
    /// dispatched worker and no `revision_task_id`; without this durable
    /// marker an attempt killed mid-rung by an engine restart is
    /// indistinguishable from a fresh `pending` row and is silently
    /// stranded — the 2026-07-18 flunge incident, where a rung-0 attempt
    /// vanished with no verdict and left its parent `blocked:
    /// merge_conflict` pointing at a dead attempt forever.
    ///
    /// Does not change `status` (kept `pending`/`running` so the existing
    /// fall-through-to-worker paths read identically) — only the marker and
    /// lease columns. Overwrites on a second call, so escalating rung 1 →
    /// rung 0 simply re-stamps the new rung. Guarded to non-terminal rows;
    /// `Ok(None)` once the attempt is terminal. Cleared by
    /// [`Self::clear_conflict_resolution_mechanical_rung`] the moment the
    /// rung concludes, and by every terminal transition.
    pub fn stamp_conflict_resolution_mechanical_rung(
        &self,
        attempt_id: &str,
        rung: i64,
        cube_lease_id: &str,
        cube_workspace_id: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET mechanical_rung_in_flight = ?2,
                    cube_lease_id             = ?3,
                    cube_workspace_id         = ?4
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, rung, cube_lease_id, cube_workspace_id],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Clear the mechanical-rung-in-flight marker (and the mechanical
    /// lease/workspace it stamped) once a mechanical rung has concluded —
    /// whether it retired the attempt or fell through to a worker. Called by
    /// `boss_engine::conflict_ladder::try_mechanical_rungs` right before it
    /// releases the leased workspace, except after a halt for sign-off (the
    /// halt stamps the attempt itself, so the mechanical lease/workspace stay
    /// recorded on the succeeded row), so a row only ever carries a
    /// non-`NULL` `mechanical_rung_in_flight` while a rung is genuinely
    /// executing. Nulling the lease/workspace here is safe: the mechanical
    /// lease is released immediately afterwards, and a fall-through worker
    /// re-stamps its own lease via
    /// [`Self::mark_conflict_resolution_running`]. No status guard — this
    /// must succeed even after the retire transition already set the row
    /// terminal. `Ok(None)` when the id is unknown.
    pub fn clear_conflict_resolution_mechanical_rung(&self, attempt_id: &str) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET mechanical_rung_in_flight = NULL,
                    cube_lease_id             = NULL,
                    cube_workspace_id         = NULL
              WHERE id = ?1",
            params![attempt_id],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Engine-side abandon: flip a non-terminal attempt to `abandoned`
    /// with the provided reason. Used for "we stepped away on purpose"
    /// terminations (parent PR closed, parent merged externally,
    /// manual override) where `failed` would be misleading. Idempotent.
    ///
    /// Clears `resolved_by_rung` back to `NULL` for the same reason as
    /// [`Self::mark_conflict_resolution_failed`]: an abandoned attempt was
    /// never resolved by any rung, so a rung-2 up-front stamp must not
    /// survive onto it.
    pub fn mark_conflict_resolution_abandoned(
        &self,
        attempt_id: &str,
        reason: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET status           = 'abandoned',
                    failure_reason   = ?2,
                    finished_at      = COALESCE(finished_at, ?3),
                    resolved_by_rung = NULL
              WHERE id = ?1
                AND status IN ('pending', 'running')",
            params![attempt_id, reason, now],
        )?;
        if rows > 0
            && let Some(updated) = query_conflict_resolution(&tx, attempt_id)?
        {
            retire_superseded_pending_conflict_attempts_in_tx(&tx, &updated.work_item_id, attempt_id, &now)?;
        }
        if rows > 0 && reason != crate::merge_conflict_merging::SUPERSEDED_STALE_HEAD {
            conflict_stop::surface_conflict_stop(&tx, attempt_id)?;
        }
        if rows > 0
            && let Some(attempt) = query_conflict_resolution(&tx, attempt_id)?
        {
            // A stale-head supersede is followed by a fresh attempt for the same
            // request, so the card stays in Merging; terminal abandons stop it.
            if reason != crate::merge_conflict_merging::SUPERSEDED_STALE_HEAD {
                crate::merge_conflict_merging::stop(&tx, &attempt.work_item_id, reason)?;
            }
        }
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Free the `UNIQUE (work_item_id, base_sha_at_trigger, head_sha_before)`
    /// slot held by a `failed` or `abandoned` attempt without touching its
    /// status or `failure_reason`, so a fresh churn-guarded attempt can be
    /// inserted at the same key while the old row keeps its history (and its
    /// effect on the churn count). Returns `None` when the row is neither
    /// `failed` nor `abandoned`.
    pub fn release_conflict_resolution_key(&self, attempt_id: &str) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET base_sha_at_trigger = NULL
              WHERE id = ?1
                AND status IN ('failed', 'abandoned')",
            params![attempt_id],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Abandon a stale `conflict_resolutions` row for supersede when the base
    /// SHA has NOT changed. Nullifies `base_sha_at_trigger` to free the
    /// `UNIQUE (work_item_id, base_sha_at_trigger, head_sha_before)` slot so
    /// the INSERT in `on_conflict_detected` can create a fresh row with the
    /// current base SHA and the churn guard can count this supersede toward
    /// the rolling window.
    ///
    /// SQLite treats NULL as distinct from every other value (including other
    /// NULLs) in UNIQUE constraints, so clearing the column releases the slot
    /// without conflicting with any future row.
    ///
    /// Use this for same-base supersedes (head moved or revision terminal, base
    /// unchanged). For base-SHA-changed supersedes, a plain
    /// `mark_conflict_resolution_abandoned` suffices because the new row will
    /// use a different UNIQUE key.
    ///
    /// The WHERE clause also accepts an already-`abandoned` row: this is how
    /// `conflict_watch` frees the UNIQUE slot for one churn-guarded retry
    /// after a prior attempt terminated as `abandoned` (typically
    /// `revision_create_failed`) but the PR is still CONFLICTING with no live
    /// fix vehicle. That call overwrites `failure_reason`, so the original
    /// abandonment reason is lost — if that provenance ever matters, only set
    /// `failure_reason` when it is currently NULL instead.
    pub fn abandon_conflict_resolution_for_supersede(
        &self,
        attempt_id: &str,
        reason: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET status              = 'abandoned',
                    failure_reason      = ?2,
                    base_sha_at_trigger = NULL,
                    finished_at         = COALESCE(finished_at, ?3)
              WHERE id = ?1
                AND status IN ('pending', 'running', 'abandoned')",
            params![attempt_id, reason, now],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Invalidate a **terminal `succeeded`** attempt whose resolution did not
    /// hold: the PR is CONFLICTING again at the SAME `(base_sha_at_trigger,
    /// head_sha_before)` UNIQUE key, so the succeeded row still occupies that
    /// slot and `insert_conflict_resolution` can never create a fresh attempt
    /// for the re-conflicting PR — the `conflict_watch` stale-base re-arm
    /// wedge (mono#1398/#1764): "succeeded crz but PR still CONFLICTING",
    /// re-detected every ~6s forever.
    ///
    /// Flips the row `succeeded → failed` with `reason` and NULLs
    /// `base_sha_at_trigger` (SQLite treats NULL as distinct in UNIQUE
    /// constraints — see [`Self::abandon_conflict_resolution_for_supersede`])
    /// so the fall-through INSERT can land exactly one fresh, churn-guarded
    /// attempt at the same key. Unlike every other terminal transition here
    /// (which all guard `status IN ('pending','running')`), this deliberately
    /// targets a `succeeded` row — the false-success record — because no other
    /// primitive can free a slot a stale success is holding. Clears
    /// `resolved_by_rung` to match the failed-transition convention. Idempotent
    /// `Ok(None)` when the row is no longer `succeeded`.
    pub fn invalidate_stale_succeeded_conflict_resolution(
        &self,
        attempt_id: &str,
        reason: &str,
    ) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET status              = 'failed',
                    failure_reason      = ?2,
                    base_sha_at_trigger = NULL,
                    resolved_by_rung    = NULL,
                    finished_at         = COALESCE(finished_at, ?3)
              WHERE id = ?1
                AND status = 'succeeded'",
            params![attempt_id, reason, now],
        )?;
        finish_attempt_update(tx, rows, attempt_id, query_conflict_resolution)
    }

    /// Read-only list of `conflict_resolutions` rows for the Phase 5
    /// `boss engine conflicts list` CLI. Filters are AND-ed; an empty
    /// `status` slice means "any status." Rows come back freshest first
    /// (`created_at DESC, id DESC`) so the CLI's first row is the row a
    /// human typically wants. `limit = None` returns every match — the
    /// CLI caps with `--limit`, so the engine doesn't apply a default.
    pub fn list_conflict_resolutions(
        &self,
        product_id: Option<&str>,
        statuses: &[String],
        work_item_id: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Vec<ConflictResolution>> {
        let conn = self.connect()?;
        ListFilterQuery::new(format!(
            "SELECT {CONFLICT_RESOLUTION_COLUMNS} FROM conflict_resolutions WHERE event_source != '{CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE}'"
        ))
        .filter_product_id(product_id)
        .filter_work_item_id(work_item_id)
        .filter_status_in(statuses)
        .order_by_created_desc()
        .limit(limit)
        .collect(&conn, map_conflict_resolution)
    }

    /// Latest `conflict_resolutions` row for `work_item_id` tagged with
    /// `event_source`, regardless of status. Used to free a colliding terminal
    /// CI-merge rebase row on the same `(base, head)` key.
    pub fn latest_conflict_resolution_for_source(
        &self,
        work_item_id: &str,
        event_source: &str,
    ) -> Result<Option<ConflictResolution>> {
        let conn = self.connect()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM conflict_resolutions
                  WHERE work_item_id = ?1 AND event_source = ?2
                  ORDER BY created_at DESC, id DESC LIMIT 1",
                params![work_item_id, event_source],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|id| query_conflict_resolution(&conn, &id))
            .transpose()
            .map(Option::flatten)
    }

    /// Reclassify a `ci_merge_rebase` row as `review_watch` when a Merge-click
    /// rebase actually hits a conflict and hands off to the conflict ladder.
    pub fn reclassify_ci_merge_rebase_as_conflict(&self, attempt_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE conflict_resolutions
                SET event_source = 'review_watch'
              WHERE id = ?1 AND event_source = ?2",
            params![attempt_id, CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE],
        )?;
        drop(conn);
        if changed > 0 {
            self.replay_ladder_outcome_counters(attempt_id)?;
        }
        Ok(changed > 0)
    }

    /// Aggregate `conflict_resolutions.conflict_diagnosis` for one
    /// product into a hotspot report (Layer 0 telemetry): per-file
    /// conflict frequency, per-file-_pair_ co-conflict frequency, and
    /// per-class counts. Backs `boss engine conflicts hotspots`.
    ///
    /// Always scoped to a single `product_id` — never a cross-product
    /// blend (design's hard requirement; hotspot data is only
    /// meaningful within one repo). `top_n` caps each ranked list
    /// (file/pair frequency) to its highest-count entries; class
    /// counts are never truncated since there are only a handful of
    /// classes. Only successful version 2 diagnoses (fetched base tip,
    /// `error` unset) are included. Historical diagnoses and failed probes
    /// remain stored but are excluded from every count: the recorded PR
    /// base could produce a trivially clean merge, and an errored probe
    /// has empty files that would otherwise count as `"unknown"`.
    /// Empty-but-successful fetched-base diagnoses still count.
    pub fn conflict_hotspots(&self, product_id: &str, top_n: usize) -> Result<ConflictHotspotReport> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT conflict_diagnosis, conflict_class FROM conflict_resolutions WHERE product_id = ?1")?;
        let rows = stmt.query_map(params![product_id], |row| {
            let diagnosis_json: Option<String> = row.get(0)?;
            let conflict_class: Option<String> = row.get(1)?;
            Ok((diagnosis_json, conflict_class))
        })?;

        let mut total_events: u64 = 0;
        let mut file_counts: HashMap<String, u64> = HashMap::new();
        let mut pair_counts: HashMap<(String, String), u64> = HashMap::new();
        let mut class_counts: HashMap<String, u64> = HashMap::new();

        for row in rows {
            let (diagnosis_json, conflict_class) = row?;
            let Some(json) = diagnosis_json else { continue };
            let Ok(diagnosis) = serde_json::from_str::<boss_conflict_diagnosis::ConflictDiagnosis>(&json) else {
                continue;
            };
            if diagnosis.schema_version != 2 || diagnosis.error.is_some() {
                continue;
            }
            total_events += 1;
            *class_counts
                .entry(conflict_class.unwrap_or_else(|| "unknown".to_owned()))
                .or_insert(0) += 1;

            let mut paths: Vec<String> = diagnosis.files.into_iter().map(|f| f.path).collect();
            paths.sort();
            paths.dedup();
            for path in &paths {
                *file_counts.entry(path.clone()).or_insert(0) += 1;
            }
            for i in 0..paths.len() {
                for j in (i + 1)..paths.len() {
                    *pair_counts.entry((paths[i].clone(), paths[j].clone())).or_insert(0) += 1;
                }
            }
        }

        let mut file_frequency: Vec<ConflictFileFrequency> = file_counts
            .into_iter()
            .map(|(path, count)| ConflictFileFrequency { path, count })
            .collect();
        file_frequency.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.path.cmp(&b.path)));
        file_frequency.truncate(top_n);

        let mut file_pair_frequency: Vec<ConflictFilePairFrequency> = pair_counts
            .into_iter()
            .map(|((path_a, path_b), count)| ConflictFilePairFrequency { path_a, path_b, count })
            .collect();
        file_pair_frequency.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| (a.path_a.as_str(), a.path_b.as_str()).cmp(&(b.path_a.as_str(), b.path_b.as_str())))
        });
        file_pair_frequency.truncate(top_n);

        let mut class_counts_vec: Vec<ConflictClassCount> = class_counts
            .into_iter()
            .map(|(class, count)| ConflictClassCount { class, count })
            .collect();
        class_counts_vec.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.class.cmp(&b.class)));

        Ok(ConflictHotspotReport {
            product_id: product_id.to_owned(),
            total_events,
            file_frequency,
            file_pair_frequency,
            class_counts: class_counts_vec,
        })
    }

    /// Reset a terminal-failure attempt back to `pending` so the
    /// dispatcher re-spawns a worker. Only valid when the row's current
    /// status is `failed` or `abandoned`; the caller (CLI) is
    /// responsible for surfacing the rejection on a non-terminal row.
    ///
    /// The reset clears `failure_reason`, `head_sha_after`, the lease
    /// triple (`cube_lease_id`, `cube_workspace_id`, `worker_id`), and
    /// `finished_at`/`started_at` — i.e. it puts the row back into the
    /// shape the dispatcher expects for a fresh pending attempt. The
    /// parent work item is also re-flipped to `blocked: merge_conflict`
    /// (if currently `in_review`) and its `blocked_attempt_id` is
    /// repointed at the reset row. Returns the reset row on success;
    /// `Ok(None)` when the id is unknown or the row is non-terminal.
    pub fn retry_conflict_resolution(&self, attempt_id: &str) -> Result<Option<ConflictResolution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        // A deferred row is a conflict nobody has tried to resolve yet, so
        // "retry" on it means "resolve it now": end the deferral as a human
        // request and leave the parent in review. The conflict watcher's
        // next pass finds the conflict released and starts the resolution
        // through the ordinary path, ladder and push gate included.
        let deferred_item: Option<String> = tx
            .query_row(
                "SELECT work_item_id FROM conflict_resolutions WHERE id = ?1 AND status = 'deferred'",
                params![attempt_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(work_item_id) = deferred_item {
            let released = crate::conflict_deferral::end_deferral_in_tx(
                &tx,
                &work_item_id,
                crate::conflict_deferral::ConflictDeferralEnd::HumanRequest,
                &now,
            )?;
            tx.commit()?;
            return Ok(released);
        }
        let was_repeated_blocker: bool = tx
            .query_row(
                "SELECT failure_reason = ?2 FROM conflict_resolutions WHERE id = ?1",
                params![attempt_id, crate::REPEATED_DECLARED_BLOCKER_REASON],
                |row| row.get::<_, Option<bool>>(0),
            )
            .optional()?
            .flatten()
            .unwrap_or(false);
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET status            = 'pending',
                    failure_reason    = NULL,
                    declared_blocker  = NULL,
                    revision_task_id  = CASE WHEN failure_reason = ?2 THEN NULL ELSE revision_task_id END,
                    head_sha_after    = NULL,
                    cube_lease_id     = NULL,
                    cube_workspace_id = NULL,
                    worker_id         = NULL,
                    started_at        = NULL,
                    finished_at       = NULL
              WHERE id = ?1
                AND status IN ('failed', 'abandoned')",
            params![attempt_id, crate::REPEATED_DECLARED_BLOCKER_REASON],
        )?;
        if rows == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let reset = query_conflict_resolution(&tx, attempt_id)?
            .with_context(|| format!("unknown conflict_resolution after retry: {attempt_id}"))?;
        if was_repeated_blocker {
            tx.execute(
                "UPDATE conflict_resolutions SET declared_blocker = NULL
                  WHERE work_item_id = ?1 AND pr_url = ?2",
                params![reset.work_item_id, reset.pr_url],
            )?;
        }
        // Re-stamp the parent's blocked state so the kanban shows the
        // card in `blocked: merge_conflict` again, and so the dispatcher
        // re-picks the row up. The flip is best-effort — if the parent
        // is already `blocked: merge_conflict` (or has been moved
        // somewhere unexpected by a human), we leave it alone.
        crate::task_status_audit::execute(
            &tx,
            "retry_conflict_resolution",
            "engine",
            "UPDATE tasks
                SET status             = 'blocked',
                    blocked_reason     = 'merge_conflict',
                    blocked_attempt_id = ?2,
                    last_status_actor  = 'engine',
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'in_review'
                AND pr_url = ?4
                AND deleted_at IS NULL",
            params![reset.work_item_id, reset.id, now, reset.pr_url],
        )?;
        // If the parent is already blocked: merge_conflict (e.g. the
        // retire path hasn't run because the conflict is still live),
        // just re-point the attempt id.
        tx.execute(
            "UPDATE tasks
                SET blocked_attempt_id = ?2,
                    updated_at         = ?3
              WHERE id = ?1
                AND status = 'blocked'
                AND blocked_reason = 'merge_conflict'
                AND deleted_at IS NULL",
            params![reset.work_item_id, reset.id, now],
        )?;
        crate::dispatch_helpers::resolve_attention_kind_in_tx(
            &tx,
            &reset.work_item_id,
            crate::LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND,
        )?;
        crate::dispatch_helpers::resolve_attention_kind_in_tx(
            &tx,
            &reset.work_item_id,
            CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
        )?;
        tx.execute(
            "UPDATE tasks SET blocked_detail = NULL WHERE id = ?1 AND blocked_reason = 'merge_conflict'",
            [&reset.work_item_id],
        )?;
        tx.commit()?;
        Ok(Some(reset))
    }

    /// Record a producer-side conflict event: a normal worker's own
    /// `cube workspace rebase` reported `REBASED_WITH_CONFLICTS`
    /// mid-task and it resolved the conflict inline, without ever
    /// going through `conflict_watch` (Layer 0 of
    /// `merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`
    /// — previously the largest source of telemetry undercount).
    /// `product_id`, `work_item_id`, and any already-open PR are
    /// resolved from `input.execution_id` so the calling worker only
    /// needs to supply what it directly observed from `cube workspace
    /// rebase`'s own output. The row is inserted already terminal
    /// (`status = 'succeeded'`) — by the time a worker calls this it
    /// has already resolved the conflict, so there is no separate
    /// pending/running lifecycle to track. `pr_url`/`pr_number` fall
    /// back to the empty-string/`0` sentinel when the task has not
    /// opened a PR yet — exactly the blind spot named in the design's
    /// evidence ("conflicts a producing worker resolves before
    /// opening its PR").
    ///
    /// With `input.deterministic_resolvers` the conflict was resolved by
    /// the deterministic resolvers during the worker's rebase, not by the
    /// worker. The row is then stamped with the deterministic rung and
    /// carries the same `deterministic` / `retired` ladder decision the
    /// engine's own conflict path records, naming the resolver per file, so
    /// both paths show up in the same rung and ladder reporting.
    pub fn record_producer_side_conflict(&self, input: ProducerConflictInsertInput) -> Result<ConflictResolution> {
        let mechanical = deterministic_resolution_reason(&input)?;
        let execution = self.get_execution(&input.execution_id)?;
        let work_item = self.get_work_item(&execution.work_item_id)?;
        let (product_id, existing_pr_url) = match work_item {
            WorkItem::Task(t) | WorkItem::Chore(t) => (t.product_id, t.pr_url),
            other => bail!(
                "execution {} work item {} is a {}, not a task/chore",
                input.execution_id,
                execution.work_item_id,
                other.primary_id(),
            ),
        };
        let pr_url = execution.pr_url.or(existing_pr_url).unwrap_or_default();
        let pr_number = boss_github::pr_url::pr_number_from_url(&pr_url)
            .map(|n| n as i64)
            .unwrap_or(0);

        let diagnosis = boss_conflict_diagnosis::ConflictDiagnosis {
            schema_version: 1,
            base_sha: "unknown".to_owned(),
            head_sha: "unknown".to_owned(),
            files: input
                .conflicted_files
                .iter()
                .map(|path| boss_conflict_diagnosis::ConflictedFile {
                    path: path.clone(),
                    marker_count: None,
                    shape: "content".to_owned(),
                })
                .collect(),
            error: None,
        };
        let conflict_class = boss_conflict_diagnosis::classify_conflict_class(&input.conflicted_files);
        let diagnosis_json =
            serde_json::to_string(&diagnosis).context("failed to serialize producer-side conflict diagnosis")?;

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(application_key) = input.application_key.as_deref()
            && let Some(existing) = get_spoke_applied_write_on(&tx, application_key)?
        {
            tx.commit()?;
            let id = serde_json::from_str::<serde_json::Value>(&existing.result_json)
                .ok()
                .and_then(|value| value.get("conflict_id")?.as_str().map(str::to_owned));
            if let Some(id) = id
                && let Some(row) = self.get_conflict_resolution(&id)?
            {
                return Ok(row);
            }
            bail!("producer conflict application key {application_key} is recorded without a conflict row");
        }
        let id = next_id("crz");
        let now = now_string();
        tx.execute(
            "INSERT INTO conflict_resolutions
                (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch,
                 status, cube_lease_id, cube_workspace_id, conflict_diagnosis,
                 created_at, started_at, finished_at, event_source, conflict_class, resolved_by_rung)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'succeeded', ?8, ?9, ?10,
                     ?11, ?12, ?13, 'producer_rebase', ?14, ?15)",
            params![
                id,
                product_id,
                execution.work_item_id,
                pr_url,
                pr_number,
                input.head_branch,
                input.base_branch,
                execution.cube_lease_id,
                execution.cube_workspace_id,
                diagnosis_json,
                now,
                now,
                now,
                conflict_class,
                if mechanical.is_some() {
                    RUNG_DETERMINISTIC_RESOLVER
                } else {
                    RUNG_FULL_WORKER
                },
            ],
        )?;
        if let Some(reason) = &mechanical {
            crate::conflict_ladder_telemetry::append_ladder_outcome_in_tx(
                &tx,
                &id,
                "deterministic",
                "retired",
                reason,
                &[],
            )?;
        }
        let inserted = query_conflict_resolution(&tx, &id)?
            .with_context(|| format!("unknown conflict_resolution after producer-side insert: {id}"))?;
        if let Some(application_key) = input.application_key.as_deref() {
            insert_spoke_applied_write_on(
                &tx,
                &SpokeAppliedWrite {
                    application_key: application_key.to_owned(),
                    host_id: input.spoke_host_id.clone().unwrap_or_default(),
                    contract: "conflict-producer/1".into(),
                    accepted: true,
                    reason: String::new(),
                    result_json: serde_json::json!({"state": "applied", "conflict_id": id}).to_string(),
                    created_at_ms: boss_engine_utils::epoch_time::now_epoch_ms() as i64,
                },
            )?;
        }
        tx.commit()?;
        if mechanical.is_some() {
            self.count_ladder_outcome("deterministic", "retired");
        }
        Ok(inserted)
    }

    /// Record a speculative-conflict-prediction event: the merge poller's
    /// Layer 4 sweep ran a throwaway, no-push engine-direct rebase of
    /// an in-review PR against current `main` and it came back conflicted.
    /// This is purely a telemetry observation — it never touches the parent
    /// task's status, never gates the escalation ladder, and is inserted
    /// already terminal (`status = 'predicted'`, a status value no
    /// dispatcher or lifecycle query ever matches: `active_conflict_
    /// resolution_for_work_item` only reads `pending`/`running`, and the
    /// churn guard above explicitly excludes `event_source =
    /// 'speculative_predicted'` rows). Feeds the hotspot report
    /// (`conflict_hotspots`) with signal from a PR *before* it would
    /// otherwise reach `conflict_watch`.
    ///
    /// `head_branch`/`base_branch` are stamped `"unknown"` — the speculative
    /// sweep only has a PR number and a leased workspace, not the branch
    /// names GitHub would return from an extra probe; they don't feed
    /// classification or aggregation (only `conflict_diagnosis`'s file
    /// paths do).
    pub fn record_speculative_conflict_prediction(
        &self,
        input: SpeculativeConflictInsertInput,
    ) -> Result<ConflictResolution> {
        let diagnosis = boss_conflict_diagnosis::ConflictDiagnosis {
            schema_version: 1,
            base_sha: "unknown".to_owned(),
            head_sha: "unknown".to_owned(),
            files: input
                .conflicted_files
                .iter()
                .map(|path| boss_conflict_diagnosis::ConflictedFile {
                    path: path.clone(),
                    marker_count: None,
                    shape: "content".to_owned(),
                })
                .collect(),
            error: None,
        };
        let conflict_class = boss_conflict_diagnosis::classify_conflict_class(&input.conflicted_files);
        let diagnosis_json =
            serde_json::to_string(&diagnosis).context("failed to serialize speculative conflict diagnosis")?;

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let id = next_id("crz");
        let now = now_string();
        tx.execute(
            "INSERT INTO conflict_resolutions
                (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch,
                 status, conflict_diagnosis, created_at, finished_at, event_source, conflict_class)
             VALUES (?1, ?2, ?3, ?4, ?5, 'unknown', 'unknown', 'predicted', ?6,
                     ?7, ?8, 'speculative_predicted', ?9)",
            params![
                id,
                input.product_id,
                input.work_item_id,
                input.pr_url,
                input.pr_number,
                diagnosis_json,
                now,
                now,
                conflict_class,
            ],
        )?;
        let inserted = query_conflict_resolution(&tx, &id)?
            .with_context(|| format!("unknown conflict_resolution after speculative-prediction insert: {id}"))?;
        tx.commit()?;
        Ok(inserted)
    }

    /// Engine-startup reconciliation for orphaned conflict-ladder attempts
    /// (the 2026-07-18 flunge restart incident). The mechanical rungs (0/1)
    /// run *inline* in the engine process — no dispatched worker, no
    /// `revision_task_id` — so if the engine restarts mid-rung the
    /// `conflict_resolutions` row is left non-terminal, the parent stays
    /// `blocked: merge_conflict` pointing at it via `blocked_attempt_id`,
    /// and nothing recovers it: the merge poller re-probes the blocked
    /// parent, but `conflict_watch::on_conflict_detected`'s re-arm path
    /// treats a pending/no-revision attempt as an "old-style crz still in
    /// flight" and declines to dispatch, forever.
    ///
    /// This one-shot startup sweep breaks that wedge. For every task
    /// `blocked: merge_conflict` whose `blocked_attempt_id` points at either
    /// (a) a row that no longer exists, or (b) a non-terminal attempt with
    /// `revision_task_id IS NULL` (an inline mechanical-rung attempt or a
    /// bare pending row that no live driver owns), it:
    ///   1. abandons the orphaned attempt and frees its UNIQUE idempotency
    ///      slot (nullifying `base_sha_at_trigger`, like
    ///      [`Self::abandon_conflict_resolution_for_supersede`]) so a fresh
    ///      attempt can land at the same key,
    ///   2. flips the parent back to `in_review` and clears
    ///      `blocked_attempt_id` + the side-table `merge_conflict` signal,
    ///      so the next merge-poller sweep re-detects the still-open
    ///      conflict and re-enters the ladder cleanly, and
    ///   3. emits an explicit trace line per recovered attempt so the death
    ///      is observable instead of silent.
    ///
    /// Revision-backed non-terminal attempts (`revision_task_id` set) are
    /// deliberately left alone: a dispatched revision worker owns them, and
    /// `conflict_watch::supersede_if_stale` already recovers one whose
    /// revision died in a restart on the next detection pass. Terminal
    /// attempts (churn-exhausted, human-owned) are also left alone — a
    /// `blocked_attempt_id` pointing at a terminal row is a legitimate
    /// resting state, not a wedge. The exception is an already abandoned
    /// restart orphan: older engines surfaced it as a stop, so recover that
    /// durable attempt too and close its obsolete attention.
    ///
    /// Safe to run only at startup, before the poller/watch loops spawn:
    /// the mechanical rungs never overlap it, so any matching row is
    /// definitively orphaned (nothing in-process is driving it).
    ///
    /// Edge case: `conflict_watch::maybe_spawn_conflict_revision` creates
    /// the revision row and then stamps `revision_task_id` back onto the
    /// attempt as two separate synchronous DB calls with no yield point in
    /// between. A kill in that narrow window leaves a revision task
    /// created but not yet latched, so this sweep sees `revision_task_id
    /// IS NULL` and treats the attempt as orphaned per criterion (b) —
    /// abandoning it and re-arming detection even though a (now-orphaned)
    /// revision task row also exists. This is the intended, safe choice:
    /// the window is a single instruction boundary (negligible exposure),
    /// and the fall-through re-detect is self-healing.
    pub fn reconcile_orphaned_conflict_ladder_attempts(&self) -> Result<Vec<RecoveredConflictLadderAttempt>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidates: Vec<OrphanedLadderCandidate> = {
            let mut stmt = tx.prepare(
                "SELECT t.id, t.product_id, t.pr_url, t.blocked_attempt_id,
                        cr.status, cr.mechanical_rung_in_flight
                 FROM tasks t
                 LEFT JOIN conflict_resolutions cr ON cr.id = t.blocked_attempt_id
                 WHERE t.status = 'blocked'
                   AND t.blocked_reason = 'merge_conflict'
                   AND t.blocked_attempt_id IS NOT NULL
                   AND t.deleted_at IS NULL
                   AND (
                         cr.id IS NULL
                      OR (cr.revision_task_id IS NULL
                          AND (cr.status IN ('pending', 'running')
                            OR (cr.status = 'abandoned' AND cr.failure_reason = ?1)))
                   )",
            )?;
            stmt.query_map([CONFLICT_RESTART_ORPHAN_REASON], |row| {
                Ok((
                    row.get::<_, String>(0)?,         // work_item_id
                    row.get::<_, String>(1)?,         // product_id
                    row.get::<_, String>(2)?,         // pr_url
                    row.get::<_, Option<String>>(3)?, // blocked_attempt_id
                    row.get::<_, Option<String>>(4)?, // cr.status (None when the row is missing)
                    row.get::<_, Option<i64>>(5)?,    // mechanical_rung_in_flight
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let now = now_string();
        let mut recovered = Vec::new();
        for (work_item_id, product_id, pr_url, blocked_attempt_id, attempt_status, rung) in candidates {
            if let Some(attempt_id) = blocked_attempt_id.as_deref()
                && let Some(attempt) = query_conflict_resolution(&tx, attempt_id)?
                && attempt
                    .ladder_outcomes
                    .as_ref()
                    .is_some_and(|outcomes| outcomes.iter().any(|outcome| outcome.outcome == "halted_for_signoff"))
            {
                crate::blocking::mark_deletion_signoff_in_tx(
                    &tx,
                    &work_item_id,
                    &pr_url,
                    None,
                    blocked_attempt_id.as_deref(),
                )?;
                mark_conflict_resolution_succeeded_at_rung_in_tx(&tx, attempt_id, None, rung.unwrap_or(0))?;
                recovered.push(RecoveredConflictLadderAttempt {
                    work_item_id,
                    product_id,
                    pr_url,
                    attempt_id: blocked_attempt_id,
                    rung,
                });
                continue;
            }
            // An interrupted mechanical rung may have pushed an unverified head.
            if rung.is_some() {
                crate::merge_conflict_merging::stop(
                    &tx,
                    &work_item_id,
                    "Resolution interrupted before safety verification",
                )?;
            }
            // Abandon the orphaned attempt when it still exists, freeing its
            // UNIQUE (work_item_id, base_sha_at_trigger, head_sha_before)
            // slot so the fall-through re-detect can insert a fresh attempt
            // at the same key.
            if attempt_status.is_some()
                && let Some(attempt_id) = blocked_attempt_id.as_deref()
            {
                tx.execute(
                    "UPDATE conflict_resolutions
                        SET status                    = 'abandoned',
                            failure_reason            = ?3,
                            base_sha_at_trigger       = NULL,
                            resolved_by_rung          = NULL,
                            mechanical_rung_in_flight = NULL,
                            finished_at               = COALESCE(finished_at, ?2)
                      WHERE id = ?1
                        AND status IN ('pending', 'running')",
                    params![attempt_id, now, CONFLICT_RESTART_ORPHAN_REASON],
                )?;
            }
            // Flip the parent back to in_review + clear the attempt pointer.
            // Guarded so a row a human moved out of blocked:merge_conflict in
            // the meantime is left alone.
            let flipped = crate::task_status_audit::execute(
                &tx,
                "reconcile_orphaned_conflict_ladder_attempts",
                "engine",
                "UPDATE tasks
                    SET status             = 'in_review',
                        blocked_reason     = NULL,
                        blocked_attempt_id = NULL,
                        blocked_detail     = NULL,
                        last_status_actor  = 'engine',
                        updated_at         = ?2
                  WHERE id = ?1
                    AND status = 'blocked'
                    AND blocked_reason = 'merge_conflict'
                    AND deleted_at IS NULL",
                params![work_item_id, now],
            )?;
            if flipped == 0 {
                continue;
            }
            dispatch_helpers::resolve_attention_kind_in_tx(
                &tx,
                &work_item_id,
                CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
            )?;
            // Clear the side-table merge_conflict signal so the polymorphic
            // clear dispatch doesn't re-fire (mirrors
            // `clear_chore_blocked_merge_conflict`).
            tx.execute(
                "UPDATE task_blocked_signals
                    SET cleared_at = ?2
                  WHERE work_item_id = ?1
                    AND reason = 'merge_conflict'
                    AND cleared_at IS NULL",
                params![work_item_id, now],
            )?;
            tracing::warn!(
                work_item_id = %work_item_id,
                pr_url = %pr_url,
                attempt_id = ?blocked_attempt_id,
                mechanical_rung_in_flight = ?rung,
                "conflict_ladder: recovered an orphaned conflict-ladder attempt at startup — the previous \
                 engine died mid-attempt (restart) and left the parent blocked:merge_conflict pointing at a \
                 dead attempt; abandoned it, freed its idempotency slot, and flipped the parent back to \
                 in_review so the watcher re-detects and re-enters the ladder",
            );
            recovered.push(RecoveredConflictLadderAttempt {
                work_item_id,
                product_id,
                pr_url,
                attempt_id: blocked_attempt_id,
                rung,
            });
        }
        tx.commit()?;
        Ok(recovered)
    }
}

/// Copy a revision run's produced commit onto conflict and CI attempts that
/// already ended without recording one. Does not overwrite a head the attempt
/// already stored, and does not write onto attempts still pending, running,
/// or deferred. The poller can retire an attempt before the revision run
/// records its commit; this fills that hole with the commit GitHub confirmed
/// for the run, not a later snapshot of the branch.
pub(crate) fn copy_revision_produced_commit_onto_ended_attempts(
    conn: &Connection,
    revision_task_id: &str,
    produced_commit: Option<&str>,
) -> Result<()> {
    let Some(head) = produced_commit.map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(());
    };
    crate::ci_superseded_budget::restore_push_in_tx(conn, revision_task_id, head)?;
    for table in ["conflict_resolutions", "ci_remediations"] {
        conn.execute(
            &format!(
                "UPDATE {table}
                    SET head_sha_after = ?2
                  WHERE revision_task_id = ?1
                    AND status NOT IN ('pending', 'running', 'deferred')
                    AND NULLIF(head_sha_after, '') IS NULL"
            ),
            params![revision_task_id, head],
        )?;
    }
    Ok(())
}

/// Shared query behind [`WorkDb::open_ci_fix_revisions_of_ended_attempts`],
/// [`WorkDb::open_conflict_revisions_of_ended_attempts`], and the ended-attempt
/// sweep in `signal_retirement`. `table` and `attempt_filter` are compile-time
/// literals from those callers (never user input); `attempt_filter` may
/// reference the attempt row as `a`.
///
/// The `in_review` arm is conflict-fix reconciliation and is gated by the
/// `merge_intent_end_reconciliation` kill switch; with it off, only
/// `todo`/`active`/`blocked` rows are returned as before.
pub(crate) fn open_revisions_of_ended_attempts(
    conn: &Connection,
    table: &str,
    created_via_prefix: &str,
    attempt_filter: &str,
    work_item_id: &str,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT t.id
           FROM {table} a
           JOIN tasks t ON t.id = a.revision_task_id
          WHERE a.work_item_id = ?1
            AND a.status NOT IN ('pending', 'running')
            {attempt_filter}
            AND t.kind = 'revision'
            AND t.created_via LIKE ?2 || '%'
            AND (t.status IN ('todo', 'active', 'blocked')
                 OR (t.status = 'in_review' AND {reconciliation_enabled} AND {undelivered}))
            AND t.deleted_at IS NULL
          ORDER BY t.id",
        undelivered = undelivered_conflict_revision_sql("t.id"),
        reconciliation_enabled = crate::merge_intent::END_RECONCILIATION_ENABLED_SQL,
    ))?;
    let rows = stmt.query_map(params![work_item_id, created_via_prefix], |row| row.get::<_, String>(0))?;
    collect_rows(rows)
}

pub(crate) fn mark_conflict_resolution_succeeded_at_rung_in_tx(
    conn: &Connection,
    attempt_id: &str,
    head_sha_after: Option<&str>,
    rung: i64,
) -> Result<Option<ConflictResolution>> {
    let now = now_string();
    let pushed = match head_sha_after {
        Some(_) => None,
        None => crate::blocking::revision_pushed_head_for_attempt(conn, "conflict_resolutions", attempt_id)?,
    };
    let head_sha_after = head_sha_after.or(pushed.as_deref());
    let rows = conn.execute(
        "UPDATE conflict_resolutions
            SET status                    = 'succeeded',
                head_sha_after            = COALESCE(?2, head_sha_after),
                finished_at               = CASE WHEN status = 'failed' THEN ?3 ELSE COALESCE(finished_at, ?3) END,
                failure_reason            = CASE WHEN status = 'failed' THEN NULL ELSE failure_reason END,
                resolved_by_rung          = COALESCE(resolved_by_rung, ?4),
                mechanical_rung_in_flight = NULL
          WHERE id = ?1
            AND (status IN ('pending', 'running')
                 OR (status = 'failed' AND failure_reason LIKE ?5))",
        params![
            attempt_id,
            head_sha_after,
            now,
            rung,
            format!("{}%", crate::conflict_stop::CONFLICT_WORKSPACE_FAILURE)
        ],
    )?;
    if rows == 0 {
        return Ok(None);
    }
    let updated = query_conflict_resolution(conn, attempt_id)?;
    if let Some(row) = &updated {
        retire_superseded_pending_conflict_attempts_in_tx(conn, &row.work_item_id, attempt_id, &now)?;
    }
    Ok(updated)
}

const WRITER_EXECUTION_KIND_SQL: &str = "kind NOT IN ('pr_review', 'pr_review_guide', 'progression', 'answer_agent')";

/// True when `work_item_id` has a live writer execution (`claimed`/`running`/
/// `waiting_human`), or has a newly queued writer execution (`queued`/`ready`/
/// `waiting_dependency`/`dispatch_paused`) on an absorbing revision or a
/// restarted `in_review` revision (one with a prior `completed` writer).
/// Used by queue-eviction retirement so a restarted `in_review` absorbing
/// revision is not retired before its new run completes.
pub(crate) fn has_active_or_queued_writer_execution_on(
    conn: &Connection,
    work_item_id: &str,
    created_via: &str,
) -> Result<bool> {
    let (started, queued, completed): (bool, bool, bool) = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM work_executions
                            WHERE work_item_id = ?1 AND {WRITER_EXECUTION_KIND_SQL}
                              AND status IN ('claimed', 'running', 'waiting_human')),
                    EXISTS(SELECT 1 FROM work_executions
                            WHERE work_item_id = ?1 AND {WRITER_EXECUTION_KIND_SQL}
                              AND status IN ('queued', 'ready', 'waiting_dependency', 'dispatch_paused')),
                    EXISTS(SELECT 1 FROM work_executions
                            WHERE work_item_id = ?1 AND {WRITER_EXECUTION_KIND_SQL}
                              AND status = 'completed')"
        ),
        params![work_item_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if started {
        return Ok(true);
    }
    let is_absorbing = !created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX);
    Ok(queued && (completed || is_absorbing))
}

/// Absorption-specific liveness predicate for non-conflict revisions.
/// Returns `Ok(Some(started))` when `task` can absorb a merge conflict (where
/// `started` is true for a running writer execution), or `Ok(None)` otherwise.
fn absorbable_revision_state_on(conn: &Connection, task: &Task) -> Result<Option<bool>> {
    if task.deleted_at.is_some() {
        return Ok(None);
    }
    let (started, queued, completed, any): (bool, bool, bool, bool) = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM work_executions
                            WHERE work_item_id = ?1 AND {WRITER_EXECUTION_KIND_SQL}
                              AND status IN ('claimed', 'running', 'waiting_human')),
                    EXISTS(SELECT 1 FROM work_executions
                            WHERE work_item_id = ?1 AND {WRITER_EXECUTION_KIND_SQL}
                              AND status IN ('queued', 'ready', 'waiting_dependency')),
                    EXISTS(SELECT 1 FROM work_executions
                            WHERE work_item_id = ?1 AND {WRITER_EXECUTION_KIND_SQL}
                              AND status = 'completed'),
                    EXISTS(SELECT 1 FROM work_executions
                            WHERE work_item_id = ?1 AND {WRITER_EXECUTION_KIND_SQL})"
        ),
        params![task.id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if started {
        return Ok(Some(true));
    }
    if task.parked_at.is_some() {
        return Ok(None);
    }
    if task.status == TaskStatus::Blocked {
        let open_question: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM operator_questions
                                WHERE work_item_id = ?1 AND status = 'open'
                                  AND {worker})
                     OR EXISTS(SELECT 1 FROM operator_question_links WHERE work_item_id = ?1 AND status = 'open')",
                worker = crate::review_retry::WORKER_QUESTION_PREDICATE_SQL,
            ),
            [&task.id],
            |row| row.get(0),
        )?;
        if open_question || (task.blocked_reason.as_deref() == Some("dependency") && queued) {
            return Ok(Some(false));
        }
        return Ok(None);
    }
    if task.status == TaskStatus::InReview {
        return Ok((completed && queued).then_some(false));
    }
    if !matches!(task.status, TaskStatus::Todo | TaskStatus::Active) {
        return Ok(None);
    }
    if queued {
        return Ok(Some(false));
    }
    if any || !task.autostart {
        return Ok(None);
    }
    let created: i64 = task.created_at.parse().unwrap_or(0);
    let now: i64 = now_string().parse().unwrap_or(0);
    Ok((now - created <= UNDISPATCHED_REVISION_GRACE_SECS).then_some(false))
}

/// Same liveness rules as [`WorkDb::is_conflict_revision_running_or_queued`],
/// evaluated on an already-open connection so a caller holding an IMMEDIATE
/// transaction sees a consistent snapshot.
///
/// Dispatches by revision provenance:
/// - Dedicated `merge-conflict:*` revisions use the merge-conflict liveness
///   rules (including architectural-mismatch question holds and `waiting_review`
///   / `parked_at` semantics).
/// - Non-conflict (absorbing) revisions use [`absorbable_revision_state_on`]
///   so any revision eligible to absorb a conflict (including a restarted
///   `in_review` revision or a `blocked:dependency` revision with a queued
///   writer) stays live across stale-attempt retirement, supersession, and
///   live-worker checks.
fn is_conflict_revision_running_or_queued_on(conn: &Connection, revision_task_id: &str) -> Result<bool> {
    let Some(task) = query_task(conn, revision_task_id)? else {
        return Ok(false);
    };
    if task.deleted_at.is_some() {
        return Ok(false);
    }
    if !task.created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX) {
        return Ok(absorbable_revision_state_on(conn, &task)?.is_some());
    }
    let status = task.status.as_str();
    let blocked_reason = task.blocked_reason.as_deref();
    let created_at = &task.created_at;
    let (started, queued, any): (bool, bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions
                        WHERE work_item_id = ?1
                          AND status NOT IN ('queued', 'ready', 'waiting_dependency',
                                             'completed', 'failed', 'abandoned', 'cancelled', 'orphaned')),
                EXISTS(SELECT 1 FROM work_executions
                        WHERE work_item_id = ?1
                          AND status IN ('queued', 'ready', 'waiting_dependency')),
                EXISTS(SELECT 1 FROM work_executions WHERE work_item_id = ?1)",
        params![revision_task_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if started {
        return Ok(true);
    }
    // A revision parked on the architectural-mismatch question or an open
    // operator question is waiting for the repo owner, not dead; and a revision
    // gated behind a prerequisite (`blocked: dependency`) with a queued/waiting
    // execution is likewise queued to run once its prerequisite clears.
    if status == "blocked"
        && ((blocked_reason == Some("dependency") && queued)
            || crate::conflict_mismatch::conflict_revision_awaits_mismatch_answer(conn, revision_task_id)?
            || conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM operator_questions
                                    WHERE work_item_id = ?1 AND status = 'open'
                                      AND {worker})
                         OR EXISTS(SELECT 1 FROM operator_question_links WHERE work_item_id = ?1 AND status = 'open')",
                    worker = crate::review_retry::WORKER_QUESTION_PREDICATE_SQL,
                ),
                [revision_task_id],
                |row| row.get(0),
            )?)
    {
        return Ok(true);
    }
    if !matches!(status, "todo" | "active") {
        return Ok(false);
    }
    if queued {
        return Ok(true);
    }
    if any {
        return Ok(false);
    }
    // Never dispatched: queued for its first dispatch, but only for a
    // grace window so an undispatchable revision cannot wedge the PR.
    let created: i64 = created_at.parse().unwrap_or(0);
    let now: i64 = now_string().parse().unwrap_or(0);
    Ok(now - created <= UNDISPATCHED_REVISION_GRACE_SECS)
}

/// True when a later (by `created_at`, then `id`) non-speculative attempt
/// for the same work item is already terminal.
fn later_terminal_conflict_attempt_exists_on(conn: &Connection, attempt: &ConflictResolution) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM conflict_resolutions
          WHERE work_item_id = ?1
            AND id != ?2
            AND status IN ('succeeded', 'failed', 'abandoned')
            AND event_source NOT IN ('speculative_predicted', ?4)
            AND (created_at > ?3 OR (created_at = ?3 AND id > ?2))",
        params![
            attempt.work_item_id,
            attempt.id,
            attempt.created_at,
            CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE
        ],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

/// Abandon older `pending` attempts for `work_item_id` that never spawned a
/// fix vehicle, now that `newer_attempt_id` exists or has just become
/// terminal. Leaves `running` rows, revision-backed pending rows, in-flight
/// mechanical rungs, and any pending row that is not strictly older than
/// the trigger (same `created_at` then `id` order as
/// [`later_terminal_conflict_attempt_exists_on`]).
pub(crate) fn retire_superseded_pending_conflict_attempts_in_tx(
    conn: &Connection,
    work_item_id: &str,
    newer_attempt_id: &str,
    now: &str,
) -> Result<usize> {
    let created_at: String = conn.query_row(
        "SELECT created_at FROM conflict_resolutions WHERE id = ?1",
        params![newer_attempt_id],
        |row| row.get(0),
    )?;
    let retired = conn.execute(
        "UPDATE conflict_resolutions
            SET status              = 'abandoned',
                failure_reason      = 'superseded_by_newer_attempt',
                base_sha_at_trigger = NULL,
                finished_at         = COALESCE(finished_at, ?3)
          WHERE work_item_id = ?1
            AND id != ?2
            AND status = 'pending'
            AND revision_task_id IS NULL
            AND mechanical_rung_in_flight IS NULL
            AND event_source NOT IN ('speculative_predicted', ?5)
            AND (created_at < ?4 OR (created_at = ?4 AND id < ?2))",
        params![
            work_item_id,
            newer_attempt_id,
            now,
            created_at,
            CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE
        ],
    )?;
    if retired > 0 {
        tracing::info!(
            work_item_id,
            new_attempt_id = newer_attempt_id,
            retired,
            "conflict_resolutions: retired older pending attempts superseded by a newer attempt",
        );
    }
    Ok(retired)
}

/// Retire a moot revision inside the caller's transaction, preserving attribution.
pub(crate) fn close_moot_revision_task_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    revision_task_id: &str,
    provenance: ArchiveProvenance<'_>,
    actor: &str,
) -> Result<Option<Task>> {
    if query_live_execution_for_work_item(conn, revision_task_id)?.is_some() {
        return Ok(None);
    }
    let Some(rev) = query_task(conn, revision_task_id)? else {
        return Ok(None);
    };
    if rev.deleted_at.is_some()
        || matches!(rev.status, TaskStatus::Done | TaskStatus::Archived)
        || (rev.status == TaskStatus::InReview
            && !conn.query_row(
                &format!(
                    "SELECT {reconciliation_enabled} AND ({undelivered})",
                    reconciliation_enabled = crate::merge_intent::END_RECONCILIATION_ENABLED_SQL,
                    undelivered = undelivered_conflict_revision_sql("?1"),
                ),
                [revision_task_id],
                |row| row.get::<_, bool>(0),
            )?)
    {
        return Ok(None);
    }
    let now = now_string();
    if crate::chain_helpers::archive_revision_task_as_actor(conn, &rev.id, &now, provenance, actor)? == 0 {
        return Ok(None);
    }
    cascade_dependents_after_prereq_status_change(pending, conn, &rev.id, "archived", &now)?;
    stage_task_board_change(pending, conn, &rev.id)?;
    query_task(conn, revision_task_id)
}

/// A failed conflict revision can have been advanced to Review by another
/// path. Retire only one with terminal runs and no delivery/publication
/// evidence; a completed revision still belongs in its PR's review history.
fn undelivered_conflict_revision_sql(revision: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM conflict_resolutions failed
            JOIN tasks revision ON revision.id = failed.revision_task_id
            WHERE revision.id = {revision} AND revision.created_via LIKE 'merge-conflict:%'
              AND failed.status IN ('failed', 'abandoned'))
         AND EXISTS (SELECT 1 FROM work_executions attempted
            WHERE attempted.work_item_id = {revision} AND attempted.kind = 'revision_implementation')
         AND NOT EXISTS (SELECT 1 FROM work_executions delivered
            WHERE delivered.work_item_id = {revision} AND delivered.kind = 'revision_implementation'
              AND (delivered.status NOT IN ('failed', 'abandoned', 'cancelled', 'orphaned')
                   OR NULLIF(delivered.pr_head_after, '') IS NOT NULL
                   OR NULLIF(delivered.revision_stop_contributed_head, '') IS NOT NULL))"
    )
}

/// The ladder reason for a producer-side conflict the deterministic
/// resolvers resolved, or `None` for one the worker resolved by hand.
///
/// A mechanical record must account for every conflicted file: a row that
/// claims the deterministic rung while a file in it was resolved by hand
/// would overstate what the resolvers handle.
fn deterministic_resolution_reason(input: &ProducerConflictInsertInput) -> Result<Option<String>> {
    if input.deterministic_resolvers.is_empty() {
        return Ok(None);
    }
    let unattributed: Vec<&str> = input
        .conflicted_files
        .iter()
        .map(String::as_str)
        .filter(|path| !input.deterministic_resolvers.contains_key(*path))
        .collect();
    if !unattributed.is_empty() || input.conflicted_files.is_empty() {
        bail!(
            "a deterministic resolution must name the resolver for every conflicted file; missing: {}",
            if unattributed.is_empty() {
                "(no conflicted files given)".to_owned()
            } else {
                unattributed.join(", ")
            }
        );
    }
    let files: Vec<String> = input
        .deterministic_resolvers
        .iter()
        .map(|(path, resolver)| format!("{path} ({resolver})"))
        .collect();
    Ok(Some(format!(
        "resolved during the worker's own rebase by deterministic resolvers: {}",
        files.join(", ")
    )))
}
