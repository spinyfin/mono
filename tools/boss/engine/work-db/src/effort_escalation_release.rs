//! Releasing a live execution after an auto-applied `effort_escalation`
//! proposal, and queueing its successor at the new effort level.

use super::executions_runs::cancel_execution_in_tx_with_provenance;
use super::*;

/// `applied_ref` prefix for an applied effort change: the
/// `effort_escalations` row id.
pub(crate) const EFFORT_ESCALATION_REF: &str = "esc";

/// `applied_ref` prefix for a release at an already-sufficient stored effort,
/// where no `effort_escalations` row exists.
pub(crate) const EFFORT_RELEASE_AT_STORED_REF: &str = "escrel";

/// Whether an `effort_escalation` proposal's durable `applied_ref` says the
/// submitting run must be released.
pub fn effort_escalation_ref_releases_run(applied_ref: &str) -> bool {
    applied_ref
        .split_once('_')
        .is_some_and(|(prefix, _)| matches!(prefix, EFFORT_ESCALATION_REF | EFFORT_RELEASE_AT_STORED_REF))
}

/// Outcome of releasing a live execution after an auto-applied
/// `effort_escalation` proposal.
#[derive(Debug, Clone)]
pub struct EffortEscalationRelease {
    pub cancelled_execution: WorkExecution,
    pub released_lease_id: Option<String>,
    pub released_workspace_path: Option<String>,
    pub successor_execution: Option<WorkExecution>,
    pub work_item: Option<WorkItem>,
}

/// Kinds whose effort-escalation successor is a same-kind `ready` row
/// with no extra membership/attempt linkage. Reviewers, conflict
/// resolution, CI remediation, and other side-table kinds recover
/// through their own retry paths.
pub(crate) fn mints_generic_effort_escalation_successor(kind: &ExecutionKind) -> bool {
    matches!(
        kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::RevisionImplementation
    )
}

impl WorkDb {
    /// Release a live execution after an accepted `effort_escalation` proposal
    /// was auto-applied: preserves workspace preference, cancels the live
    /// execution with `CancelSource::EffortEscalation` provenance, demotes an
    /// active task back to `todo`, retains lease/workspace bindings until
    /// teardown claims them to release the pane and cube lease,
    /// and mints a `ready` successor when the work item is auto-dispatchable so
    /// the next dispatch picks up the new `effort_level`.
    ///
    /// Idempotent: returns `Ok(None)` when the execution is already terminal.
    pub fn release_execution_for_effort_escalation(
        &self,
        execution_id: &str,
        reason: &str,
    ) -> Result<Option<EffortEscalationRelease>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if !existing.status.is_live() {
            return Ok(None);
        }

        let preferred_workspace_id = exec_tail::preserve_execution_workspace_preference(&tx, execution_id)?;
        let released_lease_id = existing.cube_lease_id.clone();
        let released_workspace_path = existing.workspace_path.clone();
        let now = now_string();
        let mut pending = PendingEvents::new();

        let provenance = boss_protocol::CancelProvenance::engine(
            boss_protocol::CancelSource::EffortEscalation,
            "effort_escalation",
            reason,
        );
        cancel_execution_in_tx_with_provenance(
            &tx,
            &mut pending,
            execution_id,
            CancelExecutionOpts::default(),
            Some(&provenance),
            &DecisionAuditContext::default(),
        )?;

        tx.execute(
            "UPDATE work_runs
             SET status = 'cancelled',
                 finished_at = COALESCE(finished_at, ?2),
                 result_summary = COALESCE(result_summary, ?3)
             WHERE execution_id = ?1
               AND finished_at IS NULL",
            params![execution_id, now.as_str(), reason],
        )?;
        // Leave `cube_lease_id` / `cube_workspace_id` / `workspace_path` intact
        // here so `WorkerCompletionHandler::finish_worker_teardown` can verify
        // pane death, preserve uncommitted work, and atomically claim+release
        // the cube lease via `claim_execution_workspace_release`.
        tx.execute(
            "UPDATE work_attention_items
             SET status = 'resolved', resolved_at = ?1
             WHERE execution_id = ?2
               AND kind = ?3
               AND status = 'open'",
            params![
                now.as_str(),
                execution_id,
                boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND,
            ],
        )?;

        // `start_execution_run` clears `tasks.autostart = 0` on every live run,
        // so `task.autostart` is already `false` while a worker is executing.
        // Because the worker was already running this work item, queue a
        // successor `ready` execution for the next dispatch at the escalated
        // effort level unless the item has been deleted, finished, parked,
        // deferred, marked human-driven, gated on prerequisites, or already has
        // another non-terminal execution.
        let has_other_live_or_queued: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM work_executions
                WHERE work_item_id = ?1
                  AND id != ?2
                  AND status NOT IN ('completed', 'failed', 'cancelled', 'orphaned', 'abandoned')
            )",
            params![existing.work_item_id, execution_id],
            |row| row.get(0),
        )?;
        // Generic INSERT copies `kind` but none of the side-table linkage
        // (review-batch membership, conflict/CI attempt rows keyed by worker
        // stamp). Those kinds recover through their own retry paths — a
        // cancelled PrReview member is already a dead-member candidate.
        let successor_execution = if mints_generic_effort_escalation_successor(&existing.kind)
            && !has_other_live_or_queued
            && let Some(task) = query_task(&tx, &existing.work_item_id)?
            && task.deleted_at.is_none()
            && !task.status.is_terminal()
            && !task.human_driven
            && !task.deferred
            && !super::parking::is_parked(&tx, &task.id)?
            && super::deps::gating_prereqs_for(&tx, &task.id)?.is_empty()
        {
            let prefer_is_soft = preferred_workspace_id.is_some() || existing.prefer_is_soft;
            let allow_dirty = preferred_workspace_id.is_some() || existing.allow_dirty;
            // Canonical insert: also records the driver allocation decision.
            let inserted = insert_execution(
                &tx,
                CreateExecutionInput::builder()
                    .work_item_id(existing.work_item_id.clone())
                    .kind(existing.kind)
                    .status(ExecutionStatus::Ready)
                    .repo_remote_url(existing.repo_remote_url.clone())
                    .maybe_cube_repo_id(existing.cube_repo_id.clone())
                    .priority(existing.priority)
                    .maybe_preferred_workspace_id(preferred_workspace_id.clone())
                    .prefer_is_soft(prefer_is_soft)
                    .allow_dirty(allow_dirty)
                    .build(),
            )?;
            tx.execute(
                "UPDATE work_executions
                 SET transient_failure_count = ?2,
                     owner_task_id = (SELECT owner_task_id FROM work_executions WHERE id = ?3)
                 WHERE id = ?1",
                params![inserted.id, existing.transient_failure_count, execution_id],
            )?;
            pending.push(boss_event_bus::Event::ExecutionStatusChanged {
                execution_id: inserted.id.clone(),
                task_id: task.id.clone(),
                status: ExecutionStatus::Ready.as_str().to_owned(),
            });
            query_execution(&tx, &inserted.id)?
        } else {
            None
        };

        let cancelled_execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let work_item = query_task(&tx, &existing.work_item_id)?.map(task_to_item);

        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(Some(EffortEscalationRelease {
            cancelled_execution,
            released_lease_id,
            released_workspace_path,
            successor_execution,
            work_item,
        }))
    }
}
