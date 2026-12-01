//! Admission and status restoration for reviews interrupted before worker start.
use super::dispatch_admission::primary_pr_awaits_review;
use super::*;

pub(super) fn is_bounced_review_in(conn: &Connection, id: &str) -> Result<bool> {
    Ok(primary_pr_awaits_review(conn, id)?
        && query_task(conn, id)?.is_some_and(|t| t.status == TaskStatus::Todo && t.dispatch_failed_reason.is_some()))
}

pub(super) fn restore_review_in(conn: &Connection, id: &str, actor: &str) -> Result<()> {
    crate::task_status_audit::execute(
        conn,
        "restore_dispatch_failed_review",
        actor,
        "UPDATE tasks SET status = 'in_review',
            last_status_actor = CASE WHEN status = 'todo' THEN ?2 ELSE last_status_actor END,
            updated_at = CASE WHEN status = 'todo' THEN strftime('%s','now') ELSE updated_at END,
            dispatch_failed_reason = NULL, dispatch_failed_error = NULL, dispatch_failed_at = NULL
         WHERE id = ?1 AND status IN ('todo', 'in_review') AND deleted_at IS NULL",
        params![id, actor],
    )?;
    resolve_attention_kind_in_tx(conn, id, CHURN_GUARD_PARKED_ATTENTION_KIND)?;
    resolve_attention_kind_in_tx(
        conn,
        id,
        super::review_batches::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
    )?;
    Ok(())
}

/// Clear the failure stamp without touching status or review-admission
/// attention (an active owner whose guide failed keeps running).
fn clear_dispatch_failed_stamp(conn: &Connection, id: &str) -> Result<bool> {
    let updated = crate::task_status_audit::execute(
        conn,
        "clear_dispatch_failed_stamp",
        "engine",
        "UPDATE tasks SET dispatch_failed_reason = NULL, dispatch_failed_error = NULL, dispatch_failed_at = NULL
         WHERE id = ?1 AND dispatch_failed_reason IS NOT NULL",
        [id],
    )?;
    Ok(updated > 0)
}

/// Stamp cleanup used by review recovery: the review obligation has been
/// admitted or retired, so the deferred-admission marker can close.
fn clear_dispatch_failed_stamp_and_resolve_deferred(conn: &Connection, id: &str) -> Result<bool> {
    let updated = clear_dispatch_failed_stamp(conn, id)?;
    resolve_attention_kind_in_tx(
        conn,
        id,
        super::review_batches::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
    )?;
    Ok(updated)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Drop a leftover `dispatch_failed_*` stamp without changing status
    /// and without resolving review-admission attention. Used when the
    /// recovery sweep cannot re-enable the owner (it is `in_review` or
    /// `blocked`) and leaving the stamp would keep blocking review
    /// admission. An open `pr_review_admission_deferred` marker is the
    /// owner's route into ordinary admission when no batch exists yet,
    /// so this path must leave that marker open.
    pub fn clear_dispatch_failed_stamp(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        clear_dispatch_failed_stamp(&conn, work_item_id)
    }

    /// Prefer outstanding review obligations over unrelated newer executions.
    pub fn dispatch_failure_requires_review_recovery(&self, id: &str) -> Result<bool> {
        if !self.primary_pr_awaits_review(id)? {
            return Ok(false);
        }
        let batch_owed = {
            let conn = self.connect()?;
            let due = super::review_recovery_eligibility::dispatch_failed_review_due_sql("?1");
            conn.query_row(&format!("SELECT {due}"), [id], |row| row.get::<_, bool>(0))?
        };
        if batch_owed || self.dispatch_failed_review_guide_is_owed(id)? || self.legacy_review_is_owed(id)? {
            return Ok(true);
        }
        let conn = self.connect()?;
        let ids = super::review_recovery_eligibility::item_and_guide_execution_ids_sql("?1");
        let kind: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT kind FROM work_executions
                WHERE id IN ({ids}) AND kind <> 'progression'
                  AND status = 'failed' AND started_at IS NULL
                ORDER BY created_at DESC, id DESC LIMIT 1"
                ),
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(kind.is_none_or(|kind| matches!(kind.as_str(), "pr_review" | "pr_review_guide")))
    }

    /// Count permanent attempts, including repeated failures of a reused CI row.
    pub fn count_recent_dispatch_failure_attempts(&self, id: &str, since: i64) -> Result<i64> {
        let conn = self.connect()?;
        let ids = super::review_recovery_eligibility::item_and_guide_execution_ids_sql("?1");
        Ok(conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(MAX(
                CASE WHEN e.status IN ('orphaned', 'abandoned', 'failed', 'cancelled')
                          AND CAST(e.created_at AS INTEGER) >= ?2 THEN 1 ELSE 0 END,
                (SELECT COUNT(*) FROM work_runs r WHERE r.execution_id = e.id
                    AND r.status = 'failed' AND CAST(r.created_at AS INTEGER) >= ?2)
            )), 0) FROM work_executions e WHERE e.id IN ({ids}) AND e.kind <> 'progression'"
            ),
            params![id, since],
            |row| row.get(0),
        )?)
    }

    /// Capture a bounced review before preparation changes its status.
    pub fn board_launch_restores_review(&self, id: &str) -> Result<bool> {
        let conn = self.connect()?;
        is_bounced_review_in(&conn, id)
    }

    /// Prepare batch-owned legacy retries through batch admission, never by
    /// inserting a memberless reviewer. Task effects wait for accepted launch.
    pub(super) fn prepare_legacy_review_retry(&self, input: &RequestExecutionInput) -> Result<()> {
        if !input.explicit_start {
            return Ok(());
        }
        let id = {
            let conn = self.connect()?;
            let id = resolve_friendly_work_item_id(&conn, &input.work_item_id)?
                .unwrap_or_else(|| input.work_item_id.clone());
            if !is_bounced_review_in(&conn, &id)? {
                return Ok(());
            }
            let governing =
                query_live_execution_for_work_item(&conn, &id)?.or(query_latest_execution_for_work_item(&conn, &id)?);
            if governing.is_some_and(|e| !e.status.is_terminal() && e.kind != ExecutionKind::PrReview) {
                return Ok(());
            }
            ensure_no_live_review_batch(&conn, &id)?;
            let task = query_task(&conn, &id)?.context("review task disappeared")?;
            anyhow::ensure!(
                self.pr_state_checker
                    .check(task.pr_url.as_deref().context("review PR disappeared")?)?
                    == PrOpenState::Open,
                "cannot restore review: PR is no longer open"
            );
            id
        };
        if self.pre_merge_batch_owns_review_recovery(&id)? {
            // A human gesture mints through the explicit path: generations are
            // not capped, capacity failures name themselves, and the launch
            // intent is recorded.
            anyhow::ensure!(
                self.retry_failed_review_batch(&id, self.pr_state_checker.as_ref(), true)?
                    .is_some(),
                "review batch admission deferred"
            );
            // The new generation is already committed and its reviewers are
            // dispatchable, so the row must say so now. A refused launch
            // (pool full) leaves the item in review with its reviewers
            // queued; those reviewers carry the retry.
            let conn = self.connect()?;
            restore_review_in(&conn, &id, input.audit_actor.as_deref().unwrap_or("engine"))?;
        }
        Ok(())
    }

    /// Replace the newest failed pre-merge batch. `explicit` is a human
    /// gesture (unbounded generations, records launch intent); otherwise the
    /// sweep recovers it outside the automatic generation budget.
    fn retry_failed_review_batch(
        &self,
        id: &str,
        checker: &dyn PrStateChecker,
        explicit: bool,
    ) -> Result<Option<WorkExecution>> {
        let Some(batch) = self
            .review_batches_for_cycle_root(id)?
            .into_iter()
            .find(|b| b.phase == boss_protocol::ReviewBatchPhase::PreMerge)
        else {
            return Ok(None);
        };
        let observation = checker.inspect(&batch.pr_url)?;
        if observation.open_state != PrOpenState::Open {
            return Ok(None);
        }
        if observation
            .head_sha
            .as_deref()
            .is_some_and(|head| head != batch.target_sha)
        {
            // New heads need fresh base/classification from normal admission.
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            restore_review_in(&tx, id, "engine")?;
            clear_dispatch_failed_stamp_and_resolve_deferred(&tx, id)?;
            // The marker hands even capped generations to normal admission,
            // which fetches the new head's base and classification.
            super::workitems::upsert_refreshing_work_item_attention_in_tx(
                &tx,
                id,
                super::review_batches::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
                "Review waiting for updated PR metadata",
                "The PR head changed after dispatch failed. Automatic admission will capture the new base and classification before scheduling reviewers.",
            )?;
            tx.commit()?;
            return Ok(None);
        }
        if !explicit && batch.status == boss_protocol::ReviewBatchStatus::Failed {
            let due = super::review_recovery_eligibility::dispatch_failed_review_due_sql("?1");
            if !self
                .connect()?
                .query_row(&format!("SELECT {due}"), [id], |row| row.get::<_, bool>(0))?
            {
                return Ok(None);
            }
        }
        let repo = {
            let conn = self.connect()?;
            if query_task(&conn, id)?.and_then(|t| t.pr_url).as_deref() != Some(batch.pr_url.as_str()) {
                return Ok(None);
            }
            resolve_repo_for_work_item(&conn, id)?.context("review repository missing")?
        };
        let input = ReviewBatchCreateInput::builder()
            .cycle_root_id(id)
            .pr_url(batch.pr_url)
            .pr_number(batch.pr_number)
            .phase(batch.phase)
            .base_sha(batch.base_sha)
            .target_sha(batch.target_sha)
            .classification(batch.classification)
            .single_reviewer_light(batch.single_reviewer)
            .maybe_delta_rereview_arm(batch.delta_rereview_arm)
            .maybe_legacy_task_id(batch.producing_work_item_id)
            .build();
        let dispatch = if explicit {
            self.request_pre_merge_review_batch_for_pool(input, self.review_pool_size)?
        } else {
            self.recover_pre_merge_review_batch_for_pool(input, &repo, self.review_pool_size)?
        };
        match dispatch {
            ReviewBatchDispatch::Created { executions, .. } => Ok(executions.into_iter().next()),
            ReviewBatchDispatch::ExistingBatch { batch, executions }
                if !matches!(
                    batch.status,
                    boss_protocol::ReviewBatchStatus::Completed | boss_protocol::ReviewBatchStatus::Failed
                ) =>
            {
                Ok(executions.into_iter().find(|e| !e.status.is_terminal()))
            }
            _ => Ok(None),
        }
    }

    /// Retry legacy and batch-owned reviews without bypassing batch admission.
    /// Guide recovery and review recovery are independent: neither blocks the
    /// other, and the failure stamp clears only once the review it describes
    /// has been re-admitted. Closed PRs retire the recovery stamp and any
    /// guide candidacy; probe failures preserve both.
    pub fn retry_pr_review_after_dispatch_failure(
        &self,
        work_item_id: &str,
        checker: &dyn PrStateChecker,
    ) -> Result<Option<WorkExecution>> {
        let (id, has_dispatch_failure, active) = {
            let mut conn = self.connect()?;
            let id = resolve_friendly_work_item_id(&conn, work_item_id)?.unwrap_or_else(|| work_item_id.to_owned());
            let Some(task) = query_task(&conn, &id)? else {
                return Ok(None);
            };
            if !primary_pr_awaits_review(&conn, &id)?
                || !matches!(
                    task.status,
                    TaskStatus::Todo | TaskStatus::InReview | TaskStatus::Active
                )
            {
                return Ok(None);
            }
            if checker.check(task.pr_url.as_deref().context("review PR disappeared")?)? != PrOpenState::Open {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let mut pending = PendingEvents::new();
                crate::task_status_audit::execute(
                    &tx,
                    "retire_dispatch_failed_review",
                    "engine",
                    "UPDATE tasks SET dispatch_failed_reason = NULL, dispatch_failed_error = NULL,
                     dispatch_failed_at = NULL WHERE id = ?1 AND dispatch_failed_reason IS NOT NULL",
                    [&id],
                )?;
                resolve_attention_kind_in_tx(
                    &tx,
                    &id,
                    super::review_batches::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
                )?;
                // The failed attempts stay as history; only their automatic
                // retry eligibility ends with the PR.
                super::review_guide_jobs::retire_pre_start_failed_guide_attempts_in(&tx, &id)?;
                stage_task_board_change(&mut pending, &tx, &id)?;
                commit_and_publish(tx, pending, &self.event_bus)?;
                return Ok(None);
            }
            (
                id,
                task.dispatch_failed_reason.is_some(),
                task.status == TaskStatus::Active,
            )
        };
        let (guide_owned, guide_execution) = self.retry_dispatch_failed_review_guide(&id, checker)?;
        if !has_dispatch_failure {
            if guide_execution.is_some() {
                let conn = self.connect()?;
                clear_dispatch_failed_stamp_and_resolve_deferred(&conn, &id)?;
            }
            return Ok(guide_execution);
        }
        let legacy_owed = self.legacy_review_is_owed(&id)?;
        let has_batch = self
            .review_batches_for_cycle_root(&id)?
            .iter()
            .any(|batch| batch.phase == boss_protocol::ReviewBatchPhase::PreMerge);
        let review = if has_batch && (!legacy_owed || self.pre_merge_batch_owns_review_recovery(&id)?) {
            let admitted = self.retry_failed_review_batch(&id, checker, false)?;
            if admitted.is_some() {
                let conn = self.connect()?;
                restore_review_in(&conn, &id, "engine")?;
            } else if guide_execution.is_some()
                && self
                    .review_batches_for_cycle_root(&id)?
                    .iter()
                    .find(|batch| batch.phase == boss_protocol::ReviewBatchPhase::PreMerge)
                    .is_some_and(|batch| batch.status == boss_protocol::ReviewBatchStatus::Completed)
            {
                let conn = self.connect()?;
                clear_dispatch_failed_stamp_and_resolve_deferred(&conn, &id)?;
            }
            Ok(admitted)
        } else if !legacy_owed && (guide_owned || self.review_guide_is_live(&id)? || active) {
            // Only the guide failed (or a racing sweep still sees a stale
            // stamp while its replacement guide is live); the legacy reviewer
            // is untouched, and minting another would duplicate it. The stamp
            // is owed only to the guide, so it clears once that is re-admitted.
            if guide_execution.is_some() {
                let conn = self.connect()?;
                restore_review_in(&conn, &id, "engine")?;
                clear_dispatch_failed_stamp_and_resolve_deferred(&conn, &id)?;
            }
            Ok(None)
        } else {
            self.retry_legacy_review(&id, checker).map(Some)
        };
        let review: Result<Option<WorkExecution>> = review;
        if guide_owned
            && guide_execution.is_none()
            && has_dispatch_failure
            && (review.as_ref().is_ok_and(|e| e.is_some()) || self.get_dispatch_failed_reason(&id)?.is_some())
        {
            self.stamp_dispatch_failed_preserving_status(
                &id,
                "review_guide_recovery_pending",
                "The selected guide could not be admitted; check source capture and dispatch holds.",
            )?;
        }
        match review {
            Ok(execution) => Ok(execution.or(guide_execution)),
            // The guide retry already committed; do not lose it to the
            // review half's error, which the next pass retries.
            Err(err) if guide_execution.is_some() => {
                tracing::warn!(work_item_id = %id, ?err, "review retry failed after the review guide was re-enqueued");
                Ok(guide_execution)
            }
            Err(err) => Err(err),
        }
    }

    fn legacy_review_is_owed(&self, id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_executions e
             WHERE e.work_item_id = ?1 AND e.kind = 'pr_review'
               AND e.status = 'failed'
               AND e.started_at IS NULL
               AND NOT EXISTS(SELECT 1 FROM pr_review_batch_members m WHERE m.execution_id = e.id)
               AND NOT EXISTS(SELECT 1 FROM work_executions n
                   WHERE n.work_item_id = e.work_item_id AND n.kind = e.kind
                     AND (n.created_at > e.created_at OR (n.created_at = e.created_at AND n.id > e.id))))",
            [id],
            |row| row.get(0),
        )?)
    }

    fn review_guide_is_live(&self, root_id: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM pr_review_guide_attempts a
             JOIN pr_review_guide_source_series s ON s.id = a.series_id
             WHERE s.root_task_id = ?1 AND a.status IN ('queued', 'running'))",
            [root_id],
            |row| row.get(0),
        )?)
    }

    /// Mint the legacy single reviewer and restore Review in one transaction.
    fn retry_legacy_review(&self, id: &str, checker: &dyn PrStateChecker) -> Result<WorkExecution> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exec = request_pr_review_in_tx(&tx, id, checker)?;
        restore_review_in(&tx, id, "engine")?;
        tx.commit()?;
        Ok(exec)
    }
}
