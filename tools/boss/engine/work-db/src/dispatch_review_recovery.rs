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
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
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
            super::local_worker_quarantine_store::ensure_work_item_not_quarantined_in(&conn, &id)?;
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
            anyhow::ensure!(
                self.retry_failed_review_batch(&id, self.pr_state_checker.as_ref())?
                    .is_some(),
                "review batch admission deferred or automatic generation limit reached"
            );
        }
        Ok(())
    }

    fn retry_failed_review_batch(&self, id: &str, checker: &dyn PrStateChecker) -> Result<Option<WorkExecution>> {
        let Some(batch) = self
            .review_batches_for_cycle_root(id)?
            .into_iter()
            .find(|b| b.phase == boss_protocol::ReviewBatchPhase::PreMerge)
        else {
            return Ok(None);
        };
        let observation = checker.inspect(&batch.pr_url)?;
        if observation.open_state != PrOpenState::Open
            || observation
                .head_sha
                .as_deref()
                .is_some_and(|head| head != batch.target_sha)
        {
            return Ok(None);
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
        match self.create_pre_merge_review_batch(input, &repo)? {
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
    /// Closed PRs retire the recovery stamp; probe failures preserve it.
    pub fn retry_pr_review_after_dispatch_failure(
        &self,
        work_item_id: &str,
        checker: &dyn PrStateChecker,
    ) -> Result<Option<WorkExecution>> {
        let (id, has_dispatch_failure) = {
            let conn = self.connect()?;
            let id = resolve_friendly_work_item_id(&conn, work_item_id)?.unwrap_or_else(|| work_item_id.to_owned());
            let Some(task) = query_task(&conn, &id)? else {
                return Ok(None);
            };
            if !primary_pr_awaits_review(&conn, &id)? || !matches!(task.status, TaskStatus::Todo | TaskStatus::InReview)
            {
                return Ok(None);
            }
            if checker.check(task.pr_url.as_deref().context("review PR disappeared")?)? != PrOpenState::Open {
                conn.execute(
                    "UPDATE tasks SET dispatch_failed_reason = NULL, dispatch_failed_error = NULL,
                    dispatch_failed_at = NULL WHERE id = ?1",
                    [&id],
                )?;
                return Ok(None);
            }
            (id, task.dispatch_failed_reason.is_some())
        };
        let (guide_owns_recovery, guide_execution) = self.retry_dispatch_failed_review_guide(&id, checker)?;
        if guide_owns_recovery {
            if guide_execution.is_some() {
                let conn = self.connect()?;
                restore_review_in(&conn, &id, "engine")?;
            }
            return Ok(guide_execution);
        }
        if !has_dispatch_failure {
            return Ok(None);
        }
        let execution = if self.pre_merge_batch_owns_review_recovery(&id)? {
            self.retry_failed_review_batch(&id, checker)?
        } else {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exec = request_pr_review_in_tx(&tx, &id, checker)?;
            restore_review_in(&tx, &id, "engine")?;
            tx.commit()?;
            Some(exec)
        };
        if execution.is_some() {
            let conn = self.connect()?;
            restore_review_in(&conn, &id, "engine")?;
        }
        Ok(execution)
    }
}
