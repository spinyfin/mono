use crate::dispatch_admission::{delivered_or_completed, primary_pr_awaits_review, work_item_is_deliberately_parked};
use crate::*;

/// Outcome of applying a permanent pre-start failure to a review-batch member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewBatchDispatchFailure {
    /// The execution is not a review-batch member.
    NotAMember,
    /// The whole pre-merge batch was failed because no member had started.
    BatchFailed,
    /// Only this member was marked failed, or the batch was left for the
    /// existing dead-member retry path (a started sibling, a supervisor, or
    /// a post-merge member).
    MemberMarked,
}

/// How to undo a durable claim or newly created row from
/// [`WorkDb::prepare_board_execution`] if board admission is subsequently
/// refused.
#[derive(Debug, Clone)]
pub enum BoardExecutionRollback {
    /// A newly created execution row that we hold `claimed`: cancel directly
    /// while still `claimed`.
    CancelNew,
    /// A newly created execution row whose initial claim was rejected (for
    /// example reparked to `waiting_dependency`): cancel if still never-started
    /// and not `claimed` by another dispatch.
    CancelUnclaimedNew,
    /// A pre-existing `ready` row: release `claimed -> ready`.
    ReleaseToReady,
    /// A pre-existing `waiting_dependency` row promoted during preparation:
    /// restore directly `claimed -> waiting_dependency`.
    RestoreWaitingDependency,
    /// A pre-existing stale `ci_remediation` row requeued in place during
    /// preparation: restore its prior status and workspace fields directly
    /// while still `claimed`.
    RestoreStaleCiRemediation {
        status: ExecutionStatus,
        cube_lease_id: Option<String>,
        cube_workspace_id: Option<String>,
        workspace_path: Option<String>,
        preferred_workspace_id: Option<String>,
        finished_at: Option<String>,
        pre_start_failure_count: i64,
        dispatch_not_before: Option<String>,
        last_error: Option<String>,
    },
}

// Keep this column set paired with BoardExecutionRollback::RestoreStaleCiRemediation.
pub(crate) fn requeue_ci_remediation_in_place(
    conn: &Connection,
    existing: &WorkExecution,
    preferred_workspace_id: Option<String>,
    reset_start_failure: bool,
) -> Result<()> {
    let preferred = preferred_workspace_id.or_else(|| existing.cube_workspace_id.clone());
    conn.execute(
        "UPDATE work_executions SET status = 'ready',
            cube_lease_id = NULL, cube_workspace_id = NULL, workspace_path = NULL,
            preferred_workspace_id = ?2, finished_at = NULL,
            pre_start_failure_count = CASE WHEN ?3 THEN 0 ELSE pre_start_failure_count END,
            dispatch_not_before = CASE WHEN ?3 THEN NULL ELSE dispatch_not_before END,
            last_error = CASE WHEN ?3 THEN NULL ELSE last_error END
         WHERE id = ?1",
        params![existing.id, preferred, reset_start_failure],
    )?;
    Ok(())
}

/// Prepared board execution and its durable admission result. Allocation refusals
/// retain their decision audit and row so the coordinator can report the failure.
#[derive(Debug)]
pub struct BoardExecutionPreparation {
    pub execution: WorkExecution,
    pub claimed: bool,
    pub allocation_refusal: Option<DriverAllocationRefused>,
    pub rollback: Option<BoardExecutionRollback>,
}

use boss_engine_storage_values::work_item_history::{GUIDE_DISPATCH_FAILED_BASIS, PR_REVIEW_DISPATCH_FAILED_BASIS};

#[work_db_boundary::instrument]
impl WorkDb {
    /// Returns or creates a ready execution for `work_item_id`, applying any
    /// priority / preferred-workspace overrides from the request.
    ///
    /// Friendly short ids are resolved to primary ids before any other
    /// processing, so callers do not need to pre-resolve them.
    ///
    /// If the most recent execution for this work item is still in flight
    /// (`ready` / `running` / `waiting_*`) we update its priority and
    /// preferred_workspace_id rather than creating a duplicate. If it is
    /// terminal (or absent), we insert a fresh `ready` execution.
    pub fn request_execution(&self, input: RequestExecutionInput) -> Result<WorkExecution> {
        // No live-worker oracle → assume every non-terminal execution
        // is genuinely live (the historical behaviour, kept for tests
        // that don't stand up the live registry).
        self.request_execution_with_live_check(input, |_| true)
    }

    /// Same as `request_execution`, but the caller supplies a
    /// predicate that says whether the execution id named by an
    /// existing non-terminal row corresponds to a worker that is
    /// **actually live** in the engine's slot registry. When the
    /// predicate returns `false` we treat the existing execution as
    /// stale (mark it `abandoned`, finished now) and create a fresh
    /// `ready` execution. This is what lets a kanban drag-to-Doing
    /// re-dispatch a chore whose previous worker died with the app
    /// before reaching `done`.
    ///
    /// The predicate decides whether a started run is thrown away, so
    /// it must also return `true` for a run whose worker the engine is
    /// still starting or tearing down. The slot registry alone does not
    /// know about those: a pane is registered seconds after its row
    /// turns `running`, and a failed spawn leaves the registry before
    /// its row is finished. A registry-only predicate abandons the run
    /// a dispatch has just started. Callers with a coordinator go
    /// through `ExecutionCoordinator::request_execution_via_db`, which
    /// covers both; the sweeps pass the pool's claims, which span the
    /// whole dispatch.
    ///
    /// `is_live` runs while the DB connection is held, so it must not block
    /// on coordinator locks (reservation table, driving runs) that are ever
    /// held across a DB call; use `try_lock` and treat a busy lock as live.
    ///
    /// Idempotency contract:
    /// - existing execution terminal or absent → insert new `ready`,
    /// - existing non-terminal AND predicate returns `true` → no-op
    ///   (just refresh priority / preferred_workspace_id, same as
    ///   before),
    /// - existing non-terminal AND predicate returns `false` → mark
    ///   existing `abandoned`, insert new `ready`.
    fn with_execution_request_tx<T, F>(&self, mut input: RequestExecutionInput, f: F) -> Result<T>
    where
        F: FnOnce(&rusqlite::Transaction<'_>, &mut PendingEvents, RequestExecutionInput) -> Result<T>,
    {
        self.prepare_legacy_review_retry(&input)?;
        let mut conn = self.connect()?;
        // Resolve friendly short ids to primary ids before any other check,
        // so callers do not need client-side resolution. Primary ids (task_*, proj_*, prod_*) pass through unchanged.
        if let Some(resolved) = resolve_friendly_work_item_id(&conn, &input.work_item_id)? {
            input.work_item_id = resolved;
        }
        ensure_dispatch_repo_resolvable(&mut conn, &input.work_item_id)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        match f(&tx, &mut pending, input) {
            Ok(value) => {
                commit_and_publish(tx, pending, &self.event_bus)?;
                Ok(value)
            }
            Err(err)
                if err
                    .downcast_ref::<crate::bg_cross_product_target::RepoMismatch>()
                    .is_some() =>
            {
                // Hold the item, then surface the refusal. Rolling back here
                // would drop the block, reason, and cancelled executions.
                commit_and_publish(tx, pending, &self.event_bus)?;
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    pub fn request_execution_with_live_check<F: FnOnce(&str) -> bool>(
        &self,
        input: RequestExecutionInput,
        is_live: F,
    ) -> Result<WorkExecution> {
        self.with_execution_request_tx(input, |tx, pending, input| {
            let actor = input.audit_actor.clone().unwrap_or_else(|| "engine".to_owned());
            request_execution_in_tx_with_pr_checker(pending, tx, input, is_live, &actor, self.pr_state_checker.as_ref())
        })
    }

    /// Prepare a board launch without acknowledging questions or clearing holds.
    /// The durable claim prevents the drain from racing the subsequent admission.
    pub fn prepare_board_execution<F: FnOnce(&str) -> bool>(
        &self,
        input: RequestExecutionInput,
        is_live: F,
    ) -> Result<BoardExecutionPreparation> {
        self.with_execution_request_tx(input, |tx, pending, input| {
            let actor = input
                .audit_actor
                .clone()
                .unwrap_or_else(|| boss_protocol::LAST_STATUS_ACTOR_ENGINE.to_owned());
            let operation = crate::task_status_audit::begin_operation_on(tx)?;
            // Batch admission is independent of the forced board launch: a
            // refused launch releases its queued member rather than cancelling
            // one leaf of an otherwise valid batch. A new legacy reviewer is
            // minted below, after this snapshot, and is cancelled on refusal.
            let prior_governing = query_live_execution_for_work_item(tx, &input.work_item_id)?
                .or(query_latest_execution_for_work_item(tx, &input.work_item_id)?);
            let execution = request_execution_in_tx_body(
                pending,
                tx,
                input,
                is_live,
                RequestExecutionOptions {
                    actor: &actor,
                    defer_start_effects: true,
                    pr_checker: self.pr_state_checker.as_ref(),
                    allow_bound_pr_design_restart: false,
                },
            )?;
            // Keep a reused progression stamp: the redispatch bound and churn
            // guard count by it. Overwrite only unattributed or reconcile rows.
            // Record the board start so supersede can see it on that stamp.
            stamp_owner_or_board_start(tx, &execution.id)?;
            let mut allocation_refusal = None;
            let claimed = if execution.status == ExecutionStatus::Ready {
                match crate::dispatch_claim::claim_execution_in_tx(tx, pending, &execution.id) {
                    Ok(DispatchClaimOutcome::Won) => true,
                    Ok(_) => false,
                    Err(err) => {
                        let Some(refusal) = err.downcast_ref::<DriverAllocationRefused>() else {
                            return Err(err);
                        };
                        allocation_refusal = Some(refusal.clone());
                        false
                    }
                }
            } else {
                false
            };
            let is_new = prior_governing.as_ref().map(|prior| prior.id.as_str()) != Some(execution.id.as_str());
            let rollback = if claimed {
                match prior_governing {
                    Some(prior) if prior.id == execution.id => match prior.status {
                        ExecutionStatus::WaitingDependency => Some(BoardExecutionRollback::RestoreWaitingDependency),
                        ExecutionStatus::Ready => Some(BoardExecutionRollback::ReleaseToReady),
                        status if prior.kind == ExecutionKind::CiRemediation && !status.is_pre_run() => {
                            Some(BoardExecutionRollback::RestoreStaleCiRemediation {
                                status,
                                cube_lease_id: prior.cube_lease_id,
                                cube_workspace_id: prior.cube_workspace_id,
                                workspace_path: prior.workspace_path,
                                preferred_workspace_id: prior.preferred_workspace_id,
                                finished_at: prior.finished_at,
                                pre_start_failure_count: prior.pre_start_failure_count,
                                dispatch_not_before: prior.dispatch_not_before,
                                last_error: prior.last_error,
                            })
                        }
                        _ => Some(BoardExecutionRollback::ReleaseToReady),
                    },
                    _ => Some(BoardExecutionRollback::CancelNew),
                }
            } else if is_new
                && allocation_refusal.is_none()
                && !tx
                    .query_row(
                        "SELECT dispatch_not_before_source IN (?2, ?3, ?4, ?5, ?6, ?7, ?8) FROM work_executions WHERE id=?1",
                        params![
                            execution.id,
                            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA,
                            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
                            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
                            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
                            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY,
                            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_BEDROCK_BUDGET,
                            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_OPENROUTER_BUDGET
                        ],
                        |row| row.get::<_, Option<bool>>(0),
                    )?
                    .unwrap_or(false)
            {
                Some(BoardExecutionRollback::CancelUnclaimedNew)
            } else {
                None
            };
            let execution = query_execution(tx, &execution.id).require("execution", &execution.id)?;
            operation.end()?;
            Ok(BoardExecutionPreparation {
                execution,
                claimed,
                allocation_refusal,
                rollback,
            })
        })
    }

    /// Atomically undo a board launch's durable claim and preparation effects
    /// while the execution is still `claimed`, without passing through `ready`
    /// for cancelled or restored rows so a concurrent drain cannot steal them.
    pub fn rollback_board_execution(
        &self,
        execution_id: &str,
        rollback: BoardExecutionRollback,
        cancel_reason: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = query_execution(&tx, execution_id)? else {
            return Ok(false);
        };
        if matches!(rollback, BoardExecutionRollback::CancelUnclaimedNew) {
            if existing.status.is_terminal() || existing.status == ExecutionStatus::Claimed {
                return Ok(false);
            }
        } else if existing.status != ExecutionStatus::Claimed {
            return Ok(false);
        }
        let mut pending = PendingEvents::new();
        match rollback {
            BoardExecutionRollback::CancelNew | BoardExecutionRollback::CancelUnclaimedNew => {
                executions_runs::cancel_execution_in_tx(
                    &tx,
                    &mut pending,
                    execution_id,
                    CancelExecutionOpts::builder()
                        .reason(cancel_reason)
                        .queued_only(true)
                        .build(),
                )?;
            }
            BoardExecutionRollback::ReleaseToReady => {
                tx.execute(
                    "UPDATE work_executions SET status = 'ready',
                         dispatch_wait_reason = CASE WHEN dispatch_wait_reason IN
                             ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_reason END,
                         dispatch_wait_since = CASE WHEN dispatch_wait_reason IN
                             ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_since END
                     WHERE id = ?1 AND status = 'claimed'",
                    [execution_id],
                )?;
            }
            BoardExecutionRollback::RestoreWaitingDependency => {
                tx.execute(
                    "UPDATE work_executions
                     SET status = 'waiting_dependency',
                         dispatch_wait_reason = NULL,
                         dispatch_wait_since = NULL
                     WHERE id = ?1 AND status = 'claimed'",
                    [execution_id],
                )?;
                if let Some(restored) = query_execution(&tx, execution_id)? {
                    stage_execution_status_changed(&mut pending, &restored);
                }
            }
            BoardExecutionRollback::RestoreStaleCiRemediation {
                status,
                cube_lease_id,
                cube_workspace_id,
                workspace_path,
                preferred_workspace_id,
                finished_at,
                pre_start_failure_count,
                dispatch_not_before,
                last_error,
            } => {
                tx.execute(
                    "UPDATE work_executions
                     SET status                 = ?2,
                         cube_lease_id          = ?3,
                         cube_workspace_id      = ?4,
                         workspace_path         = ?5,
                         preferred_workspace_id = ?6,
                         finished_at            = ?7,
                         pre_start_failure_count = ?8,
                         dispatch_not_before = ?9,
                         last_error = ?10,
                         dispatch_wait_reason   = NULL,
                         dispatch_wait_since    = NULL
                     WHERE id = ?1 AND status = 'claimed'",
                    params![
                        execution_id,
                        status.as_str(),
                        cube_lease_id,
                        cube_workspace_id,
                        workspace_path,
                        preferred_workspace_id,
                        finished_at,
                        pre_start_failure_count,
                        dispatch_not_before,
                        last_error,
                    ],
                )?;
                if let Some(restored) = query_execution(&tx, execution_id)? {
                    stage_execution_status_changed(&mut pending, &restored);
                }
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(true)
    }

    /// Commit the accepted move and explicit-start effects together with launch
    /// intent. A failed validation or intent write rolls every effect back.
    pub fn commit_board_launch(&self, input: RequestExecutionInput, execution_id: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        self.commit_board_launch_in_tx(&tx, &mut pending, input, execution_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// The writes of [`Self::commit_board_launch`], for a caller that adds
    /// its own to the same transaction.
    pub(crate) fn commit_board_launch_in_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        input: RequestExecutionInput,
        execution_id: &str,
    ) -> Result<()> {
        let actor = input
            .audit_actor
            .as_deref()
            .unwrap_or(boss_protocol::LAST_STATUS_ACTOR_ENGINE);
        let restore_review = (input.restore_review
            || crate::dispatch_review_recovery::is_bounced_review_in(tx, &input.work_item_id)?)
            && query_execution(tx, execution_id)?.is_some_and(|execution| execution.kind == ExecutionKind::PrReview);
        if restore_review {
            crate::dispatch_review_recovery::restore_review_in(tx, &input.work_item_id, actor)?;
        } else {
            self.update_task_in_tx(
                tx,
                pending,
                &input.work_item_id,
                WorkItemPatch::builder().status("active").build(),
                crate::task_status_audit::WriteAttribution {
                    actor,
                    provenance: input.audit_basis.as_deref(),
                },
            )?;
        }
        let execution = request_execution_in_tx_with_live_check(pending, tx, input, |_| true)?;
        anyhow::ensure!(
            execution.id == execution_id,
            "board launch execution changed during admission"
        );
        Ok(())
    }

    /// Re-fire the automated review pipeline for `work_item_id`'s
    /// currently-open PR by enqueuing a fresh `pr_review` execution.
    ///
    /// Accepts a friendly short id or a primary `task_…` id. The single
    /// dispatch path used by the dead-review auto-recovery sweep
    /// (`boss_engine::pr_review_recovery`) and repair sweeps — see
    /// [`dispatch_helpers::request_pr_review_in_tx`] for the full refusal
    /// conditions and idempotency contract.
    pub fn request_pr_review(&self, work_item_id: &str, pr_checker: &dyn PrStateChecker) -> Result<WorkExecution> {
        let mut conn = self.connect()?;
        let resolved = resolve_friendly_work_item_id(&conn, work_item_id)?.unwrap_or_else(|| work_item_id.to_owned());
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = request_pr_review_in_tx(&tx, &resolved, pr_checker)?;
        tx.commit()?;
        Ok(execution)
    }

    /// Idempotently enqueue a `pr_review` execution for `work_item_id`, from
    /// the automatic reviewer-enqueue path in `finalize_pr_transition`.
    ///
    /// Unlike [`Self::request_pr_review`], this does not probe GitHub or
    /// refuse when another execution is live for the item — the caller (mid
    /// PR-completion finalisation, already holding a freshly-detected open
    /// PR) is itself the producing execution's completion, so a fresh
    /// live-execution check would spuriously trip on that very execution.
    /// It exists solely to make "does a non-terminal `pr_review` execution
    /// already exist for this item" and "insert one" atomic: two
    /// independent PR-completion triggers (the Stop-hook path and the
    /// merge-poller's `pr_recheck` sweep) can each reach the reviewer-
    /// enqueue check around the same moment, before either has recorded its
    /// completion — without this atomicity both would insert a `pr_review`
    /// execution for the same unchanged head sha, producing two independent
    /// reviews and two duplicate findings revisions from a single push.
    ///
    /// The `Immediate` transaction acquires sqlite's write lock at `BEGIN`,
    /// so a concurrent caller blocks (up to the configured `busy_timeout`)
    /// until this one commits, instead of racing the same check-then-insert.
    ///
    /// Returns `(execution, is_new)`; `is_new = false` means an existing
    /// live/non-terminal `pr_review` execution was reused rather than a
    /// duplicate being created.
    /// Returns [`LiveReviewBatchOwnsCycle`] when a live batch owns the cycle,
    /// even if a legacy execution exists; callers must preserve the review hold.
    pub fn create_pr_review_execution_dedup(
        &self,
        work_item_id: &str,
        repo_remote_url: &str,
    ) -> Result<(WorkExecution, bool)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_no_live_review_batch(&tx, work_item_id)?;
        if let Some(existing) = existing_nonterminal_pr_review_execution(&tx, work_item_id)? {
            tx.commit()?;
            return Ok((existing, false));
        }
        let execution = insert_execution(
            &tx,
            CreateExecutionInput::builder()
                .work_item_id(work_item_id.to_owned())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(repo_remote_url.to_owned())
                .build(),
        )?;
        tx.commit()?;
        Ok((execution, true))
    }

    /// Repo-resolution precheck that does not create or mutate any
    /// `work_executions` row. The kanban drag-to-Doing path calls this
    /// before flipping `tasks.status = 'active'` so a deterministic
    /// dispatch failure (no product default repo, no per-task
    /// override) rejects the `UpdateWorkItem` instead of leaving the
    /// card stuck in Doing with no worker (bug #679). Shares the same
    /// error text and sticky attention item that the request-execution
    /// path writes, so the kanban Attention lane sees the same shape
    /// regardless of which trigger surfaced the problem.
    pub fn precheck_dispatch_repo(&self, work_item_id: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let resolved = resolve_friendly_work_item_id(&conn, work_item_id)?.unwrap_or_else(|| work_item_id.to_owned());
        ensure_dispatch_repo_resolvable(&mut conn, &resolved)
    }

    /// Demote `tasks.status = 'active'` rows that never made it past
    /// dispatch — i.e., no `work_runs` row was ever recorded for any
    /// of the work item's executions — back to `todo`. Any non-terminal
    /// executions on those work items are stamped `abandoned` in the
    /// same transaction so the dispatcher won't pick them up after the
    /// demote.
    ///
    /// This is the boot-time "ghost active" sweep: a chore can land in
    /// `tasks.status = 'active'` without ever spawning a worker if the
    /// previous engine crashed between flipping the kanban status and
    /// claiming a slot, or if a `RequestExecution` raced ahead of the
    /// dispatcher and no slot was free. The Doing column should not
    /// show those — they have no run history and should fall back to
    /// the To-Do lane so the human can retry.
    ///
    /// Demotion also stamps `last_status_actor = 'engine'` so the
    /// kanban surface can distinguish the engine's auto-demote from a
    /// human drag, and returns the per-row `product_id` so the caller
    /// can publish a work-item-changed event on the product's topic —
    /// without that event the UI keeps showing the card in Doing
    /// until the next manual refetch.
    ///
    /// Returns one [`HealedGhostActive`] per demoted row. Items whose
    /// executions already produced a run (active worker that crashed,
    /// terminated cleanly, or is still executing) are left alone —
    /// `reconcile_active_dispatch` handles those via re-dispatch.
    pub fn heal_ghost_active_chores(&self) -> Result<Vec<HealedGhostActive>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidates: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT t.id, t.product_id FROM tasks t
                 WHERE t.status = 'active'
                   AND t.deleted_at IS NULL
                   AND COALESCE(t.human_driven, 0) = 0
                   AND NOT EXISTS (
                       SELECT 1 FROM work_runs wr
                       JOIN work_executions we ON wr.execution_id = we.id
                       WHERE we.work_item_id = t.id
                   )",
            )?;
            stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut healed = Vec::new();
        let mut pending = PendingEvents::new();
        let now = now_string();
        for (work_item_id, product_id) in candidates {
            // Abandon any non-terminal executions so they don't get
            // picked up by the dispatcher after the demote. Terminal
            // executions are left alone — they're already settled.
            let abandoned_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM work_executions
                     WHERE work_item_id = ?1
                       AND status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')",
                )?;
                stmt.query_map(params![work_item_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            // One operation per healed item: the abandonments and the
            // status demotion below share an `operation_id`.
            let operation = crate::task_status_audit::begin_operation(&tx)?;
            crate::task_status_audit::abandon(
                &tx,
                crate::task_status_audit::abandon_cause::GHOST_ACTIVE_DEMOTED,
                "UPDATE work_executions
                 SET status = 'abandoned',
                     finished_at = COALESCE(finished_at, ?2)
                 WHERE work_item_id = ?1
                   AND status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')",
                params![work_item_id, now],
            )?;
            for execution_id in &abandoned_ids {
                stage_execution_terminal(&mut pending, &tx, execution_id, &work_item_id)?;
            }
            // Demote the kanban status. Use a guarded update so we
            // don't race a concurrent move to `done`/`archived`.
            // Stamps `last_status_actor = 'engine'` so the kanban can
            // render "demoted by engine: dispatch never reached a
            // worker" instead of attributing the move to the human who
            // last touched the row.
            //
            // The abandoned never-started rows this writes are reminted
            // by `reconcile_work_item_execution` once the item is
            // runnable again (autostart on). That is intended: the heal
            // clears the ghost `active` card, and the next reconcile
            // queues a fresh run rather than treating the withdraw as a
            // finished attempt.
            let updated = crate::task_status_audit::execute(
                &tx,
                "heal_ghost_active_chores",
                "engine",
                "UPDATE tasks
                 SET status = 'todo',
                     last_status_actor = 'engine',
                     updated_at = ?2
                 WHERE id = ?1
                   AND status = 'active'
                   AND deleted_at IS NULL",
                params![work_item_id, now],
            )?;
            operation.end()?;
            if updated > 0 {
                healed.push(HealedGhostActive {
                    work_item_id,
                    product_id,
                });
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(healed)
    }

    /// Reconciliation sweep: abandon any `queued` / `ready` /
    /// `waiting_dependency` execution whose work item is a task in a
    /// terminal status (`done` / `archived`) or soft-deleted.
    /// A dispatchable execution has no business existing against a closed
    /// row — it can never be picked up (the dispatcher only surfaces
    /// non-terminal work items) and just confuses `bossctl agents list` /
    /// `boss chore show` with a phantom pending run.
    ///
    /// This is the startup-time backstop for the create-time guards in
    /// `reconcile_revision_execution`, `block_pending_revisions_on_parent_close`,
    /// and `request_execution_in_tx_with_live_check`: those stop *new*
    /// stranded executions from being created, this cleans up any that
    /// slipped through before the fix shipped (or from a future regression).
    /// Run alongside [`Self::heal_ghost_active_chores`] at engine startup.
    ///
    /// Excludes members of a `post_merge` review batch: that batch's cycle
    /// root is `done` by construction (the merge poller creates the batch
    /// in the same pass that marks the root merged), so `t.status IN
    /// (done, archived)` is true for it from the instant it exists and
    /// would otherwise strand a post-merge reviewer waiting for a slot
    /// across an engine restart.
    pub fn abandon_stranded_executions_on_closed_work_items(&self) -> Result<Vec<AbandonedStrandedExecution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidates: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT we.id, we.work_item_id
                 FROM work_executions we INDEXED BY work_executions_ready_idx
                 CROSS JOIN tasks t ON t.id = we.work_item_id
                 WHERE we.status IN ('queued', 'ready', 'waiting_dependency', 'claimed')
                   AND (
                     t.deleted_at IS NOT NULL
                     OR (
                       t.status IN ('done', 'archived')
                       AND NOT EXISTS (
                         SELECT 1
                         FROM pr_review_batch_members m
                         JOIN pr_review_batches b ON b.id = m.batch_id
                         WHERE m.execution_id = we.id AND b.phase = 'post_merge'
                       )
                     )
                   )",
            )?;
            stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let now = now_string();
        let mut abandoned = Vec::new();
        let mut pending = PendingEvents::new();
        for (execution_id, work_item_id) in candidates {
            let updated = crate::task_status_audit::abandon(
                &tx,
                crate::task_status_audit::abandon_cause::CLOSED_ITEM_STRANDED,
                "UPDATE work_executions
                 SET status = 'abandoned',
                     finished_at = COALESCE(finished_at, ?2)
                 WHERE id = ?1
                   AND status IN ('queued', 'ready', 'waiting_dependency', 'claimed')",
                params![execution_id, now],
            )?;
            if updated > 0 {
                stage_execution_terminal(&mut pending, &tx, &execution_id, &work_item_id)?;
                abandoned.push(AbandonedStrandedExecution {
                    execution_id,
                    work_item_id,
                });
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(abandoned)
    }

    /// Demote a single `active` work item back to `todo` after its
    /// dispatch failed before a worker ever came up (e.g. the worker
    /// pane could not be spawned because no app session was registered,
    /// libghostty IPC dropped, or the slot was busy). Without this the
    /// card is stranded in the Doing column behind a dead execution and
    /// the orphan-active sweep keeps re-dispatching the same doomed
    /// spawn every cycle. Demoting it surfaces the failure as a return
    /// to To-Do so the human can retry deliberately.
    ///
    /// Guarded on `status = 'active'` so a concurrent move to
    /// `done`/`archived`/`blocked` is never stomped. Stamps
    /// `last_status_actor = 'engine'` (same as `heal_ghost_active_chores`)
    /// so the kanban attributes the demote to the engine, not the human
    /// who last touched the row. Returns `true` if a row was demoted.
    pub fn demote_active_work_item_to_todo(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        let updated = crate::task_status_audit::execute(
            &conn,
            "demote_active_work_item_to_todo",
            "engine",
            "UPDATE tasks
             SET status = 'todo',
                 last_status_actor = 'engine',
                 updated_at = ?2
             WHERE id = ?1
               AND status = 'active'
               AND deleted_at IS NULL",
            params![work_item_id, now],
        )?;
        Ok(updated > 0)
    }

    /// Record a durable dispatch failure after pre-start retries are exhausted.
    ///
    /// PR-bound primary tasks and chores preserve or restore `in_review`
    /// without changing autostart. Other todo/active items return to Backlog
    /// with autostart disabled. Deliberate and churn parks always use the
    /// Backlog branch; review-phase parks use attention items instead.
    ///
    /// The failure stamp drives both the board banner and cooldown recovery.
    /// The recovery sweep preserves the churn limits and never retries a
    /// deliberate park without human action. A successfully admitted retry,
    /// positive host selection, or a real run start clears the stamp.
    /// Attention reconcile clears only stamps refuted by a later run start;
    /// an enabled host alone cannot establish driver/capability eligibility.
    ///
    /// Returns true exactly when a row was updated.
    pub fn bounce_dispatch_failed_to_backlog(
        &self,
        work_item_id: &str,
        reason: &str,
        error_text: &str,
    ) -> Result<bool> {
        self.bounce_dispatch_failed_to_backlog_for_kind(work_item_id, reason, error_text, None)
    }

    /// [`Self::bounce_dispatch_failed_to_backlog`] with the failed execution's
    /// kind. The in-review move applies only to `pr_review`; other kinds on a
    /// PR-bound item are stamped without changing status so a CI-remediation
    /// (or other non-review) start failure is not turned into a review retry.
    /// Only todo/active owners can be recovered by the non-review sweep;
    /// blocked/in-review owners surface the execution attention item instead.
    pub fn bounce_dispatch_failed_to_backlog_for_kind(
        &self,
        work_item_id: &str,
        reason: &str,
        error_text: &str,
        kind: Option<ExecutionKind>,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        if !matches!(
            reason,
            CHURN_GUARD_DISPATCH_FAILED_REASON | DELIBERATE_PARK_DISPATCH_FAILED_REASON
        ) && primary_pr_awaits_review(&conn, work_item_id)?
        {
            let review_kind = kind.as_ref().is_none_or(|kind| *kind == ExecutionKind::PrReview);
            if !review_kind {
                drop(conn);
                return self.stamp_dispatch_failed_for_status(work_item_id, reason, error_text, reason, true);
            }
            // PR-bound review items must never be demoted to Backlog (`todo`)
            // or have `autostart` cleared; keep/restore `in_review` and stamp
            // the dispatch failure so the card surfaces it and the recovery
            // sweep retries the review once dispatch capacity returns.
            let updated = crate::task_status_audit::execute(
                &conn,
                PR_REVIEW_DISPATCH_FAILED_BASIS,
                "engine",
                "UPDATE tasks
                 SET status = 'in_review',
                     last_status_actor = 'engine',
                     dispatch_failed_reason = ?2,
                     dispatch_failed_error = ?3,
                     dispatch_failed_at = ?4,
                     updated_at = ?4
                 WHERE id = ?1
                   AND status IN ('todo', 'active', 'in_review')
                   AND deleted_at IS NULL",
                params![work_item_id, reason, error_text, now],
            )?;
            return Ok(updated > 0);
        }
        let updated = crate::task_status_audit::execute(
            &conn,
            reason,
            "engine",
            "UPDATE tasks
             SET status = 'todo',
                 autostart = 0,
                 last_status_actor = 'engine',
                 dispatch_failed_reason = ?2,
                 dispatch_failed_error = ?3,
                 dispatch_failed_at = ?4,
                 updated_at = ?4,
                 progression_grace_waived_at = CASE WHEN ?2 = 'deliberate_park' THEN strftime('%s','now')
                                                    ELSE progression_grace_waived_at END
             WHERE id = ?1
               AND status IN ('todo', 'active')
               AND deleted_at IS NULL",
            params![work_item_id, reason, error_text, now],
        )?;
        Ok(updated > 0)
    }

    /// Stamp a dispatch failure on a review guide's owning item without
    /// touching its status. A guide failing before start says nothing about
    /// the owner's implementation or review: an active (or dragged-back)
    /// owner must stay where it is, and the stamp exists only to surface the
    /// failure and schedule the guide's retry.
    pub fn stamp_dispatch_failed_preserving_status(
        &self,
        work_item_id: &str,
        reason: &str,
        error_text: &str,
    ) -> Result<bool> {
        self.stamp_dispatch_failed_for_status(work_item_id, reason, error_text, GUIDE_DISPATCH_FAILED_BASIS, false)
    }

    fn stamp_dispatch_failed_for_status(
        &self,
        work_item_id: &str,
        reason: &str,
        error_text: &str,
        basis: &str,
        recoverable_only: bool,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let updated = crate::task_status_audit::execute(
            &tx,
            basis,
            "engine",
            "UPDATE tasks
             SET dispatch_failed_reason = ?2, dispatch_failed_error = ?3, dispatch_failed_at = ?4,
                 updated_at = ?4
             WHERE id = ?1 AND deleted_at IS NULL
               AND (NOT ?5 OR status IN ('todo', 'active'))",
            params![work_item_id, reason, error_text, now, recoverable_only],
        )?;
        if updated == 0 {
            tx.commit()?;
            return Ok(false);
        }
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(true)
    }

    /// Work items previously bounced to Backlog by
    /// [`Self::bounce_dispatch_failed_to_backlog`] (a pre-spawn dispatch
    /// failure exhausted its immediate retries), still schedulable, and
    /// whose `dispatch_failed_at` is older than `min_age_secs` — the
    /// candidate set for `boss_engine::dispatch_failure_recovery_sweep`.
    /// Also includes `in_review` items with a bound primary PR whose review
    /// dispatch failed and stamped `dispatch_failed_reason` without clearing
    /// `autostart`.
    /// Selected review guides that failed before start are also candidates
    /// after their attempt's cooldown, even if a successful sibling already
    /// cleared the task's banner; their attempt remains the recovery evidence.
    /// Mirrors [`Self::list_orphan_active_candidates`]'s shape for the
    /// pre-spawn side of the reconciliation story.
    pub fn list_dispatch_failed_recovery_candidates(&self, min_age_secs: i64) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let now_secs: i64 = boss_engine_utils::epoch_time::now_epoch_secs();
        let cutoff = now_secs - min_age_secs;
        // A parked row's stale failure stamp says nothing about now: the sweep
        // must not retry a parked row, and it re-enters this listing once
        // un-parked.
        let upkeep = crate::parking::upkeep_eligible_task_sql("t");
        let owed_guide = crate::review_recovery_eligibility::owed_pre_start_failed_guide_sql(
            "t.id",
            "AND CAST(a.finished_at AS INTEGER) < ?1",
        );
        let mut stmt = conn.prepare(&format!(
            "SELECT t.id FROM tasks t
             WHERE (
                 (t.status IN ('todo', 'active') AND t.autostart = 0)
                 OR (t.status IN ('in_review', 'active') AND t.kind != 'revision'
                     AND t.pr_url IS NOT NULL AND TRIM(t.pr_url) != '')
                 OR (t.status IN ('todo', 'active') AND t.dispatch_failed_reason IS NOT NULL
                     AND t.kind != 'revision'
                     AND t.pr_url IS NOT NULL AND TRIM(t.pr_url) != '')
             )
               AND t.deleted_at IS NULL
               AND ((t.dispatch_failed_reason IS NOT NULL
                     AND t.dispatch_failed_at IS NOT NULL
                     AND CAST(t.dispatch_failed_at AS INTEGER) < ?1)
                    OR {owed_guide})
               AND {upkeep}
               -- A conflict revision whose attempt failed in workspace
               -- preparation is recovered only by the conflict-workspace
               -- probe; respawning it here would repeat the same refusal.
               AND NOT EXISTS (
                   SELECT 1 FROM conflict_resolutions cr
                    WHERE cr.revision_task_id = t.id AND cr.status = 'failed'
                      AND cr.failure_reason LIKE ?2 || '%')
             ORDER BY CAST(t.dispatch_failed_at AS INTEGER) ASC, t.id ASC",
        ))?;
        let rows = stmt.query_map(params![cutoff, crate::CONFLICT_WORKSPACE_FAILURE], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// True when `work_item_id` is a non-revision task/chore with a bound PR.
    pub fn primary_pr_awaits_review(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        primary_pr_awaits_review(&conn, work_item_id)
    }

    /// Apply a permanent pre-start dispatch failure to a review-batch member.
    ///
    /// A whole pre-merge batch is failed only when no member of it has started
    /// — the all-hosts-down case. A started sibling, a supervisor (which only
    /// dispatches after leaves have run), or a post-merge member is marked
    /// failed on its own so the existing dead-member retry and quorum path
    /// can recover the role.
    pub fn fail_review_batch_for_dispatch_failure(
        &self,
        execution_id: &str,
        reason: &str,
        error_text: &str,
    ) -> Result<ReviewBatchDispatchFailure> {
        self.fail_review_batch_for_dispatch_failure_with_pr_state(execution_id, reason, error_text, None)
    }

    pub fn fail_review_batch_for_dispatch_failure_with_pr_state(
        &self,
        execution_id: &str,
        reason: &str,
        error_text: &str,
        ended_pr_state: Option<PrOpenState>,
    ) -> Result<ReviewBatchDispatchFailure> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let member = crate::review_batches::member_for_execution_in(&tx, execution_id)?;
        let Some(member) = member else {
            tx.commit()?;
            return Ok(ReviewBatchDispatchFailure::NotAMember);
        };
        let batch = crate::review_batches::review_batch_by_id_in(&tx, &member.batch_id)?;
        let Some(batch) = batch else {
            tx.commit()?;
            return Ok(ReviewBatchDispatchFailure::NotAMember);
        };
        if batch.phase != boss_protocol::ReviewBatchPhase::PreMerge {
            tx.commit()?;
            return Ok(ReviewBatchDispatchFailure::MemberMarked);
        }
        let none_started: bool = tx.query_row(
            &format!(
                "SELECT {} FROM pr_review_batches b WHERE b.id = ?1",
                crate::review_batches::NO_BATCH_MEMBER_STARTED
            ),
            [&batch.id],
            |row| row.get(0),
        )?;
        if member.role == boss_protocol::ReviewBatchMemberRole::Supervisor || !none_started {
            let now = now_string();
            tx.execute(
                "UPDATE pr_review_batch_members SET status = 'failed', terminal_at = ?1, updated_at = ?1
                 WHERE id = ?2 AND status IN ('pending', 'running')",
                params![now, member.id],
            )?;
            if member.attempt >= 2 {
                // The dead-member candidate query skips leaves already on
                // their last attempt, so nothing else will evaluate quorum
                // for this permanently settled role.
                let registry = boss_engine_driver::DriverRegistry::default();
                let mut pending = PendingEvents::new();
                crate::review_batches::try_advance_review_batch_quorum_in_tx(&tx, &batch.id, &registry, &mut pending)?;
                commit_and_publish(tx, pending, &self.event_bus)?;
                return Ok(ReviewBatchDispatchFailure::MemberMarked);
            }
            tx.commit()?;
            return Ok(ReviewBatchDispatchFailure::MemberMarked);
        }
        let now = now_string();
        let mut pending = PendingEvents::new();
        let siblings = {
            let mut stmt = tx.prepare(
                "SELECT e.id FROM work_executions e
                JOIN pr_review_batch_members m ON m.execution_id = e.id
                WHERE m.batch_id = ?1 AND e.status IN ('queued', 'ready', 'claimed', 'waiting_dependency')",
            )?;
            stmt.query_map([&batch.id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        // Started siblings finish teardown normally. Never-started siblings
        // must not keep a failed generation live or dispatch after replacement.
        for id in siblings {
            executions_runs::cancel_execution_in_tx(
                &tx,
                &mut pending,
                &id,
                CancelExecutionOpts {
                    queued_only: true,
                    reason: Some(format!("review batch dispatch failed: {reason}")),
                    ..Default::default()
                },
            )?;
        }
        tx.execute(
            "UPDATE pr_review_batch_members SET status = 'failed', terminal_at = ?1, updated_at = ?1
             WHERE batch_id = ?2 AND status IN ('pending', 'running')",
            params![now, batch.id],
        )?;
        if !matches!(
            batch.status,
            boss_protocol::ReviewBatchStatus::Completed | boss_protocol::ReviewBatchStatus::Failed
        ) {
            let title = crate::pr_terminal_watch::review_batch_dispatch_failed_title(reason);
            let mut body = format!(
                "Review batch `{}` for {} failed to dispatch (`{reason}`): {error_text}",
                batch.id, batch.pr_url,
            );
            if reason == WORKSPACE_POSITIONING_REFUSED
                && let Some(state @ (PrOpenState::Merged | PrOpenState::ClosedUnmerged)) = ended_pr_state
            {
                body.push_str(&format!(
                    "\n\n{}",
                    crate::pr_terminal_watch::ended_pr_positioning_refusal_marker(state)
                ));
            }
            crate::review_batches::fail_review_batch_with_attention(
                &mut pending,
                &tx,
                &batch,
                &now,
                &title,
                body,
                boss_activity_ledger::ReviewFailure::Genuine,
            )?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(ReviewBatchDispatchFailure::BatchFailed)
    }

    /// Current `tasks.dispatch_failed_reason` for `work_item_id`, if any.
    ///
    /// `boss_engine::dispatch_failure_recovery_sweep` uses this to tell a row
    /// parked by [`Self::bounce_churn_guard_parked_to_backlog`]
    /// (`reason = `[`crate::CHURN_GUARD_DISPATCH_FAILED_REASON`]`)
    /// apart from an ordinary pre-spawn dispatch failure, so it can apply
    /// the orphan sweep's own tighter
    /// [`crate::ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD`]/
    /// [`crate::ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS`] instead of
    /// this sweep's looser 5-in-24h guard — otherwise the churn park's
    /// 3-in-1h contract would not survive the move off `active` status onto
    /// `dispatch_failed_reason`.
    pub fn get_dispatch_failed_reason(&self, work_item_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let reason: Option<String> = conn
            .query_row(
                "SELECT dispatch_failed_reason FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(reason)
    }

    /// Reverse of [`Self::bounce_dispatch_failed_to_backlog`]: re-enable
    /// `autostart` on a work item the engine previously parked after a
    /// pre-spawn dispatch failure, so the fresh `ready` execution the
    /// caller creates next renders as dispatch-pending again instead of
    /// silently sitting in Backlog. Guarded on `dispatch_failed_reason
    /// IS NOT NULL` so it's a no-op against a work item that isn't
    /// actually parked in this state (e.g. a race against a human's own
    /// retry). Returns `true` iff a row was updated.
    ///
    /// Callers that also call `request_execution` afterwards should
    /// prefer [`Self::reenable_and_request_execution_with_live_check`],
    /// which runs both in one transaction so a `request_execution`
    /// failure can't strand the item with `autostart` flipped back on
    /// but no fresh execution — see that method's docs.
    fn reenable_autostart_after_dispatch_failure_in_tx(conn: &Connection, work_item_id: &str) -> Result<bool> {
        let now = now_string();
        let updated = crate::task_status_audit::execute(
            conn,
            "reenable_autostart_after_dispatch_failure_in_tx",
            "engine",
            "UPDATE tasks
             SET autostart = 1,
                 last_status_actor = 'engine',
                 updated_at = ?2
             WHERE id = ?1
               AND status IN ('todo', 'active')
               AND deleted_at IS NULL
               AND dispatch_failed_reason IS NOT NULL",
            params![work_item_id, now],
        )?;
        Ok(updated > 0)
    }

    /// Atomic combination of [`Self::reenable_autostart_after_dispatch_failure_in_tx`]
    /// and [`Self::request_execution_with_live_check`], used by
    /// `boss_engine::dispatch_failure_recovery_sweep` to give a work item
    /// bounced by [`Self::bounce_dispatch_failed_to_backlog`] another
    /// shot after its cooldown elapses.
    ///
    /// Both steps run in the *same* transaction. This matters because
    /// `request_execution_in_tx_with_live_check` can `bail!` (repo
    /// became unresolvable, a gating dependency reappeared, ...), and
    /// if the autostart re-enable had already been committed in an
    /// earlier, separate transaction, that failure would leave the
    /// item with `autostart = 1` but `dispatch_failed_reason` still
    /// set and no new execution — invisible to both
    /// `list_dispatch_failed_recovery_candidates` (requires
    /// `autostart = 0`) and `rescan_active_dispatch` (requires `status
    /// = 'active'`), i.e. permanently stranded. Running both in one
    /// transaction means a `request_execution` failure rolls the
    /// autostart flip back too, leaving the item exactly as it was
    /// before this call — still a valid candidate for the next sweep
    /// pass.
    ///
    /// Returns `Ok(None)` if the item was no longer eligible for
    /// re-enable (raced a human retry, or the row moved on) — nothing
    /// left to do. Returns `Ok(Some(execution))` on success.
    pub fn reenable_and_request_execution_with_live_check<F: FnOnce(&str) -> bool>(
        &self,
        work_item_id: &str,
        mut input: RequestExecutionInput,
        is_live: F,
    ) -> Result<Option<WorkExecution>> {
        let mut conn = self.connect()?;
        if let Some(resolved) = resolve_friendly_work_item_id(&conn, &input.work_item_id)? {
            input.work_item_id = resolved;
        }
        ensure_dispatch_repo_resolvable(&mut conn, &input.work_item_id)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if work_item_is_deliberately_parked(&tx, work_item_id)?
            || !Self::reenable_autostart_after_dispatch_failure_in_tx(&tx, work_item_id)?
        {
            tx.commit()?;
            return Ok(None);
        }
        let mut pending = PendingEvents::new();
        if input.audit_basis.is_none() {
            input.audit_basis = Some("dispatch_failure_recovery".to_owned());
        }
        let execution = request_execution_in_tx_with_live_check(&mut pending, &tx, input, is_live)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(execution))
    }

    /// Re-issue `RequestExecution` for every non-deleted task / chore
    /// whose status is `active` but whose latest execution is terminal
    /// (or which has no execution). This is the engine-startup
    /// rehydration described in `work-kanban.md` §3 of the
    /// Doing-column dispatch contract: the kanban Doing column is
    /// supposed to mirror "running or queued," and after a crash the
    /// only remaining signal of "this was supposed to be running" is
    /// `tasks.status = 'active'`. Returns the work item ids that were
    /// re-dispatched so the caller can log them.
    ///
    /// `is_live` is the same predicate `request_execution_with_live_check`
    /// uses. Engine startup runs reconcile *before* any worker spawn
    /// could have happened, so the natural caller passes a closure that
    /// returns `false` for everything — every existing non-terminal
    /// execution is treated as stale and re-dispatched. Tests that
    /// don't stand up a live registry can pass `|_| true` to keep the
    /// pre-live-check semantics.
    pub fn reconcile_active_dispatch<F: Fn(&str) -> bool>(&self, is_live: F) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Active, non-deleted task/chore rows are the candidate set.
        let candidate_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM tasks
                 WHERE status = 'active' AND deleted_at IS NULL",
            )?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut redispatched = Vec::new();
        let mut pending = PendingEvents::new();
        for work_item_id in candidate_ids {
            if !parking::upkeep_eligible(&tx, &work_item_id)? {
                tracing::debug!(%work_item_id, "active dispatch: skipping parked row");
                continue;
            }
            if work_item_is_human_driven(&tx, &work_item_id)?
                || !deps::gating_prereqs_for(&tx, &work_item_id)?.is_empty()
            {
                continue;
            }
            // Decide whether this work item needs a fresh ready
            // execution. The candidate cases are:
            //   - no execution at all → yes,
            //   - latest execution terminal → yes,
            //   - latest execution non-terminal but `is_live`
            //     reports the slot is gone → yes (stale row).
            if delivered_or_completed(&tx, &work_item_id)? {
                continue;
            }
            let existing = query_latest_execution_for_work_item(&tx, &work_item_id)?;
            let needs_dispatch = match &existing {
                Some(existing) => existing.status.is_terminal() || !is_live(&existing.id),
                None => true,
            };
            if !needs_dispatch {
                continue;
            }
            // Deliberate park is blocking on this automatic path.
            // `autostart` is deliberately not consulted: it is single-shot
            // and every legitimately recoverable row already has it
            // cleared. Only a blocked declaration (or an open park
            // attention item) holds the row; a worker that simply died
            // across the restart still rehydrates.
            match work_item_is_deliberately_parked(&tx, &work_item_id) {
                Ok(true) => {
                    tracing::info!(
                        work_item_id = %work_item_id,
                        "reconcile_active_dispatch: skipping redispatch — this row's run ended in a \
                         deliberate park (`bossctl work start` resumes it)",
                    );
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %work_item_id,
                        ?err,
                        "reconcile_active_dispatch: skipping redispatch — could not read the row's \
                         park state; refusing to redispatch on an unknown admission state",
                    );
                    continue;
                }
            }
            // When the predecessor was orphaned by the startup reaper
            // (worker pane died across the engine restart), default
            // the new ready row's `preferred_workspace_id` to the
            // orphan's `cube_workspace_id`. The orphan's workspace
            // typically still holds in-flight commits the human wants
            // resumed — without this hint the dispatcher would lease
            // any free workspace and the fresh worker would start
            // against `main` on an unrelated branch. This hint covers
            // orphaned predecessors. The shared request helper separately
            // restores the durable preference of a deliberately blocked run.
            // When the predecessor was orphaned, carry forward both its
            // workspace and the allow_dirty flag so the recovering worker
            // reclaims the dirty workspace in place (uncommitted WIP
            // intact) rather than cube resetting it or falling back to
            // a fresh workspace that has no patch.
            let is_orphaned_predecessor = existing
                .as_ref()
                .map(|prev| prev.status == ExecutionStatus::Orphaned)
                .unwrap_or(false);
            let preferred_workspace_id = existing
                .as_ref()
                .filter(|_| is_orphaned_predecessor)
                .and_then(|prev| prev.cube_workspace_id.clone());
            request_execution_in_tx_with_live_check(
                &mut pending,
                &tx,
                RequestExecutionInput::builder()
                    .work_item_id(work_item_id.clone())
                    .maybe_preferred_workspace_id(preferred_workspace_id)
                    .allow_dirty(is_orphaned_predecessor)
                    .audit_basis("reconcile_active_dispatch")
                    .build(),
                |run_id| is_live(run_id),
            )?;
            redispatched.push(work_item_id);
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(redispatched)
    }

    /// Steady-state counterpart of [`Self::reconcile_active_dispatch`]
    /// used by the dispatcher when a worker frees up. Re-issues
    /// `RequestExecution` for every active task/chore whose latest
    /// execution is missing or terminal — i.e., the items the
    /// create-time dispatch couldn't place because the pool was full
    /// or whose worker died after the kanban moved them to `active`.
    ///
    /// Differs from `reconcile_active_dispatch` in three ways:
    ///
    /// 1. Honours the per-task `autostart` flag. Items with
    ///    `autostart=false` are deliberately parked in `active` until
    ///    a human resumes them — the on-free rescan must not
    ///    auto-restart them silently. The startup reconcile rehydrates
    ///    them once because everything is being brought back online,
    ///    but a recurring rescan would loop on a chore that died for
    ///    a reason the user already opted out of auto-handling.
    /// 2. Skips items that are dependency-gated (a `blocks` prereq is
    ///    still unmet) instead of bailing the whole transaction.
    /// 3. Orders the candidate set by `tasks.updated_at ASC` so the
    ///    rescan acts FIFO — the chore that has been waiting longest
    ///    gets the freed worker first.
    ///
    /// Items whose latest execution is still non-terminal (`ready`,
    /// `running`, `waiting_*`) are left alone — `kick()` already
    /// consumes the `ready` queue, and the others are owned by a
    /// live worker or the dependency engine. Returns the work item
    /// ids that were freshly redispatched so the caller can log them.
    pub fn rescan_active_dispatch(&self) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // FIFO by `updated_at` so the chore that has been waiting
        // longest gets the freed worker. `id` is the deterministic
        // tie-breaker for rows that share an updated_at second.
        let candidates: Vec<(String, bool)> = {
            let mut stmt = tx.prepare(
                "SELECT id, autostart FROM tasks
                 WHERE status = 'active' AND deleted_at IS NULL
                 ORDER BY updated_at ASC, id ASC",
            )?;
            stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut redispatched = Vec::new();
        let mut pending = PendingEvents::new();
        for (work_item_id, autostart) in candidates {
            if !parking::upkeep_eligible(&tx, &work_item_id)? {
                tracing::debug!(%work_item_id, "active dispatch: skipping parked row");
                continue;
            }
            if work_item_is_human_driven(&tx, &work_item_id)?
                || !deps::gating_prereqs_for(&tx, &work_item_id)?.is_empty()
            {
                continue;
            }
            if !autostart {
                continue;
            }
            if delivered_or_completed(&tx, &work_item_id)? {
                continue;
            }
            let needs_dispatch = match query_latest_execution_for_work_item(&tx, &work_item_id)? {
                Some(existing) => existing.status.is_terminal(),
                None => true,
            };
            if !needs_dispatch {
                continue;
            }
            // Independent of the `autostart` gate above: a blocked
            // declaration parks the row even if `autostart` is still 1
            // (the flag is single-shot and is not the park discriminator).
            match work_item_is_deliberately_parked(&tx, &work_item_id) {
                Ok(true) => {
                    tracing::info!(
                        work_item_id = %work_item_id,
                        "rescan_active_dispatch: skipping redispatch — this row's run ended in a \
                         deliberate park (`bossctl work start` resumes it)",
                    );
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %work_item_id,
                        ?err,
                        "rescan_active_dispatch: skipping redispatch — could not read the row's \
                         park state; refusing to redispatch on an unknown admission state",
                    );
                    continue;
                }
            }
            request_execution_in_tx_with_live_check(
                &mut pending,
                &tx,
                RequestExecutionInput::builder()
                    .work_item_id(work_item_id.clone())
                    .audit_basis("rescan_active_dispatch")
                    .build(),
                // `|_| true` keeps any non-terminal execution intact —
                // the on-free rescan only ever fires this branch when
                // the latest execution is terminal anyway, so the
                // closure is unreachable in the redispatch path.
                |_| true,
            )?;
            redispatched.push(work_item_id);
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(redispatched)
    }

    /// Return the work item ids whose `tasks.status = 'active'` but
    /// whose latest execution is NOT in `running` (no live worker is
    /// currently driving the slot). Used by the dispatcher to surface
    /// the "active vs slot" invariant when the worker pool stalls so a
    /// human reviewing the engine log can spot a divergence between
    /// `boss chore list --status active` and `bossctl agents list`.
    ///
    /// Items whose latest execution is `ready` (queued behind a full
    /// pool) are included — they're the canonical "queued ghost" the
    /// invariant is meant to catch.
    pub fn list_active_chores_without_live_run(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT t.id FROM tasks t
             WHERE t.status = 'active'
               AND t.deleted_at IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM work_executions we
                   WHERE we.work_item_id = t.id
                     AND we.status = 'running'
               )",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Return the work item ids that are candidates for orphan-active
    /// redispatch. A candidate satisfies all of:
    ///
    /// 1. `tasks.status = 'active'` and not deleted.
    /// 2. `tasks.updated_at` is more than `min_age_secs` old (guards
    ///    against false-positive on a fresh transition whose worker is
    ///    still spinning up).
    /// 3. No `ready` execution exists (if one does, it is already
    ///    queued for dispatch; no action needed).
    ///
    /// The caller is responsible for checking whether the latest
    /// non-terminal execution (if any) is claimed by a live worker
    /// slot — that check requires in-memory worker-pool state that the
    /// DB layer does not have access to.
    ///
    /// Excludes items whose latest **`pr_review`** execution is a
    /// *terminal-but-not-completed* one (`orphaned`/`abandoned`/`failed`/
    /// `cancelled`) — i.e. a reviewer pass that died (host failure,
    /// cube-lease reap, crash) without ever finalizing. The "latest"
    /// comparison is scoped to `pr_review`-kind rows so an unrelated
    /// terminal execution of a different kind created afterwards (e.g. a
    /// churned `chore_implementation` retry) never masks a still-dead
    /// review. A `running`/`waiting_human` `pr_review` is unaffected by
    /// this exclusion (it is still a candidate here, handled by the
    /// existing running-reviewer defense-in-depth check below) — only the
    /// dead ones are diverted. `execution_kind_for_work_item` has no
    /// notion of `pr_review` (it only derives the task-kind-based
    /// implementation kinds), so if this sweep redispatched a dead-review
    /// item it would wrongly spawn a fresh implementer on top of an
    /// already-open PR instead of re-running the reviewer. Those items are
    /// handled exclusively by `boss_engine::pr_review_recovery`, which creates
    /// the correct `pr_review` execution kind.
    ///
    /// Also excludes a task **deliberately held** `active` pending an
    /// automated review pass: `completion/pr_transition.rs`'s
    /// `ReviewerEnqueued` path leaves the producing task `active` with no
    /// live execution while a `pr_review_batches` row runs the review, and
    /// that is legitimate hold state, not an orphan. The exclusion is a
    /// non-terminal (`collecting`/`supervising`/`applying`) **pre_merge**
    /// batch on the task's review-cycle root (resolved the same way
    /// [`WorkDb::review_cycle_root_id`] does: walk `parent_task_id` while
    /// `kind = 'revision'`, via the shared [`crate::cycle_root_walk_cte`]).
    /// This matches
    /// [`Self::list_tasks_awaiting_pre_merge_review_admission`]'s live-batch
    /// predicate, with one extra freshness check: the live batch only masks
    /// while the held task's latest producer `work_executions.pr_head_after`
    /// is unknown or still equals `b.target_sha`. "Latest" is the newest
    /// non-`pr_review` row by `finished_at`/`id`, **including** a NULL or
    /// empty stamp — `fetch_pr_head_after` is fail-open, so an older known
    /// SHA must not stand in for a newer unknown head. That column is
    /// written by `record_worker_pr_completion` at hold time (unlike
    /// `tasks.pr_head_sha`, which the hold path never stamps and the merge
    /// poller does not probe on `active` rows). A later producer completion
    /// that records a different head restores orphan-sweep visibility
    /// without waiting for the batch-stale reaper. An unknown
    /// `pr_head_after` still excludes, so the common first-PR hold (fetch
    /// failed, or a test that does not stamp the column) is not treated as
    /// an orphan. The COALESCE-to-`target_sha` fallback lives *inside* the
    /// latest-producer SELECT, so a task with no producer row at all does
    /// not inherit a sibling's live batch — multiple active task rows can
    /// share one `cycle_root_id` (a chain root plus a revision). Scoping to
    /// non-terminal status still clears the hold the moment the batch
    /// reaches `completed`/`failed`.
    pub fn list_orphan_active_candidates(&self, min_age_secs: i64) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let now_secs: i64 = boss_engine_utils::epoch_time::now_epoch_secs();
        orphan_active_candidates::<&str>(&conn, now_secs - min_age_secs, None)
    }

    /// Return every non-terminal, non-deleted work item with an open PR
    /// whose latest **`pr_review`** execution either died before finalizing
    /// or completed without an informative verdict — see
    /// [`DeadPrReviewCandidate`]. Used by
    /// `boss_engine::pr_review_recovery`'s sweep to auto-refire the review
    /// pipeline for a PR whose reviewer died mid-run (host failure,
    /// cube-lease reap, crash) so the PR is never silently left unreviewed.
    ///
    /// A non-`completed` terminal status means finalization never ran. A
    /// `completed` status is also dead when its verdict is `gave_up` (the
    /// reviewer finalized without a `ReviewResult`) or when the pass has no
    /// verdict row and was created after `pr_review_verdicts` existed.
    /// `dropped_duplicate_head` is not dead: that pass produced a result
    /// and an earlier informative row already covers the same head.
    ///
    /// The "latest" comparison is scoped to `kind = 'pr_review'` rows only
    /// (not the item's latest execution of ANY kind) — a work item can
    /// accumulate unrelated terminal executions of other kinds (e.g. a
    /// churned `chore_implementation` retry) after its review died without
    /// that superseding the dead review; scoping by kind is what makes this
    /// query answer "has a fresh review been attempted since the last one
    /// died," not "is a pr_review the single most recent row of any kind."
    pub fn list_dead_pr_review_candidates(&self) -> Result<Vec<DeadPrReviewCandidate>> {
        let conn = self.connect()?;
        let candidate_where = crate::review_verdicts::dead_pr_review_candidate_where_sql("t", "we", "we2");
        // Releasing a never-started batch abandons its leaves and removes
        // their membership rows. The deferred marker (part of `eligible`)
        // routes those roots back through batch admission rather than minting
        // a legacy reviewer.
        let sql = format!(
            // Read once a minute. Open tasks come from the partial index
            // `tasks_open_idx`, then each one's reviews; left to itself the
            // planner walks every task in the product, closed ones included.
            "SELECT t.id, we.id, we.status
             FROM tasks t INDEXED BY tasks_open_idx
             CROSS JOIN work_executions we ON we.work_item_id = t.id
             WHERE {candidate_where}
             ORDER BY t.updated_at ASC, t.id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            let status: String = row.get(2)?;
            Ok(DeadPrReviewCandidate {
                work_item_id: row.get(0)?,
                execution_id: row.get(1)?,
                execution_status: status.parse().map_err(|e: String| {
                    rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, e.into())
                })?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Count how many terminal executions (`orphaned`, `abandoned`,
    /// `failed`, `cancelled`) the work item has produced within the
    /// trailing `since_epoch_secs` window, optionally restricted to a
    /// single execution `kind`. Used by the orphan-active and
    /// `pr_review`-recovery churn guards to stop auto-redispatching a work
    /// item that keeps dying.
    ///
    /// `kind = Some(ExecutionKind::PrReview)` is what
    /// `boss_engine::pr_review_recovery`'s churn guard passes instead of
    /// `None`: a work item routinely accumulates terminal
    /// `chore_implementation`/`revision_implementation` retries in the same
    /// trailing window a review is dispatched in (they happen back-to-back
    /// as part of the same work session), and those are unrelated to
    /// whether the *review* itself is healthy. Counting them against the
    /// review's churn budget means a single transient review failure (a
    /// `SlotBusy` desync, a spawn-ack timeout) can trip the guard
    /// immediately — parking the item and leaving the PR permanently
    /// unreviewed instead of getting the retry the guard is supposed to
    /// allow. Every other `pr_review`-recovery query in this file (see
    /// [`Self::list_dead_pr_review_candidates`]) is already scoped to
    /// `kind = 'pr_review'` for the same reason.
    ///
    /// `cancelled` is included alongside `orphaned`/`abandoned`/`failed` so
    /// this counts the same dead-execution statuses
    /// [`Self::list_dead_pr_review_candidates`] treats as review-dead;
    /// otherwise a review that repeatedly ends `cancelled` would never
    /// accumulate toward the guard and would be refired every sweep pass.
    pub fn count_recent_terminal_executions(
        &self,
        work_item_id: &str,
        since_epoch_secs: i64,
        kind: Option<ExecutionKind>,
    ) -> Result<i64> {
        let conn = self.connect()?;
        let ids = crate::review_recovery_eligibility::item_and_guide_execution_ids_sql("?1");
        let exclude_splits = crate::churn_split_exemption::exclusion_clause(&conn)?;
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM work_executions
              WHERE id IN ({ids})
                AND (kind = ?2 OR (?2 IS NULL AND kind <> 'progression'))
                AND terminal_cause IS NULL
                AND status IN ('orphaned', 'abandoned', 'failed', 'cancelled')
                AND CAST(created_at AS INTEGER) >= ?3 {exclude_splits}"
            ),
            params![work_item_id, kind.map(|k| k.as_str()), since_epoch_secs],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Churn count for a PR-bound review owner: one per recently failed
    /// pre-merge batch generation plus any terminal execution that is not a
    /// batch member. A failed generation owns two or three leaf executions
    /// plus cancelled siblings, so counting executions would trip the sweep's
    /// churn guard after a couple of generations of one outage.
    pub fn count_recent_review_dispatch_failures(&self, work_item_id: &str, since_epoch_secs: i64) -> Result<i64> {
        let conn = self.connect()?;
        let ids = crate::review_recovery_eligibility::item_and_guide_execution_ids_sql("?1");
        conn.query_row(
            &format!(
                "SELECT
               (SELECT COUNT(*) FROM pr_review_batches
                 WHERE cycle_root_id = ?1 AND phase = 'pre_merge' AND status = 'failed'
                   AND CAST(created_at AS INTEGER) >= ?2)
             + (SELECT COUNT(*) FROM work_executions
                 WHERE id IN ({ids})
                   AND kind <> 'progression'
                   AND id NOT IN (SELECT execution_id FROM pr_review_batch_members WHERE execution_id IS NOT NULL)
                   AND terminal_cause IS NULL
                   AND status IN ('orphaned', 'abandoned', 'failed', 'cancelled')
                   AND CAST(created_at AS INTEGER) >= ?2)"
            ),
            params![work_item_id, since_epoch_secs],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Same candidate set as [`Self::count_recent_terminal_executions`]
    /// but returns the execution ids themselves (most recent first) so a
    /// churn-guard trip can point the operator at the specific failing
    /// runs instead of just a count. See
    /// [`Self::file_churn_guard_parked_attention`].
    pub fn list_recent_terminal_execution_ids(
        &self,
        work_item_id: &str,
        since_epoch_secs: i64,
        kind: Option<ExecutionKind>,
    ) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let ids = crate::review_recovery_eligibility::item_and_guide_execution_ids_sql("?1");
        let exclude_splits = crate::churn_split_exemption::exclusion_clause(&conn)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM work_executions
              WHERE id IN ({ids})
                AND (kind = ?2 OR (?2 IS NULL AND kind <> 'progression'))
                AND terminal_cause IS NULL
                AND status IN ('orphaned', 'abandoned', 'failed', 'cancelled')
                AND CAST(created_at AS INTEGER) >= ?3 {exclude_splits}
              ORDER BY created_at DESC, id DESC",
        ))?;
        let rows = stmt.query_map(
            params![work_item_id, kind.map(|k| k.as_str()), since_epoch_secs],
            |row| row.get::<_, String>(0),
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The ids of the trailing run of *unproductive* terminal executions
    /// for `work_item_id` — newest first, stopping at the first execution
    /// that is not one of `orphaned`/`abandoned`/`failed`/`cancelled`.
    ///
    /// Time-independent companion to
    /// [`Self::count_recent_terminal_executions`], for the half of the
    /// orphan-redispatch churn guard a slow failure loop cannot outrun (see
    /// [`crate::ORPHAN_REDISPATCH_CHURN_GUARD_CONSECUTIVE_THRESHOLD`]).
    /// The trailing-window count answers "how hot is this row right now";
    /// this answers "how many times in a row has this row burned a worker
    /// without ever delivering", which no amount of elapsed time erodes.
    ///
    /// A `completed` execution ends the run and resets the count to zero —
    /// including a non-terminal one (`ready`, `running`, ...), which is a
    /// run that has not failed yet and must not be read as a strike. Only
    /// an unbroken streak of dead executions counts, so a row that worked
    /// and later died once starts from one strike, not from its lifetime
    /// failure total.
    ///
    /// Every execution `kind` counts, matching the orphan sweep's own
    /// `kind = None` trailing-window count: that sweep redispatches the
    /// work item, not a particular kind, so every dead run on the row is
    /// evidence about the row. The one exception is `progression`: it is the
    /// engine's own administrative run bound to the stuck item, not an attempt
    /// at the item's work, so a progression run neither strikes the item nor
    /// (by completing) resets its streak. Progression keeps its own failure
    /// accounting (`progression_candidates`).
    ///
    /// A run that ended in an accepted over-limit split is passed over, as in
    /// the windowed counts: it neither strikes the item nor resets the streak
    /// (see `churn_split_exemption`).
    pub fn list_consecutive_unproductive_terminal_execution_ids(&self, work_item_id: &str) -> Result<Vec<String>> {
        self.list_consecutive_unproductive_terminal_execution_ids_since(work_item_id, None)
    }

    /// [`Self::list_consecutive_unproductive_terminal_execution_ids`] that stops
    /// at the first execution created before `since_epoch_secs`, as if the
    /// streak began there. The orphan sweep passes the item's last un-park time
    /// (see [`Self::last_unparked_at`]): executions that died before the owner
    /// decided to try again are not strikes against the first attempt after it.
    /// `None` counts the whole history.
    pub fn list_consecutive_unproductive_terminal_execution_ids_since(
        &self,
        work_item_id: &str,
        since_epoch_secs: Option<i64>,
    ) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let exclude_splits = crate::churn_split_exemption::exclusion_clause(&conn)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id, status, CAST(created_at AS INTEGER) FROM work_executions
              WHERE work_item_id = ?1 AND kind <> 'progression' AND terminal_cause IS NULL {exclude_splits}
              ORDER BY created_at DESC, id DESC",
        ))?;
        let rows = stmt.query_map(params![work_item_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, status, created_at) = row?;
            if !matches!(status.as_str(), "orphaned" | "abandoned" | "failed" | "cancelled") {
                break;
            }
            if let (Some(floor), Some(created_at)) = (since_epoch_secs, created_at)
                && created_at < floor
            {
                break;
            }
            out.push(id);
        }
        Ok(out)
    }

    /// Count recent `pr_review` attempts that did not yield a durable
    /// judgement: dead terminal attempts plus completed give-ups (and
    /// post-`pr_review_verdicts` completions that never wrote a verdict).
    /// Dropped-duplicate completions do not count — they are covered by an
    /// earlier informative pass. Both review recovery paths share this
    /// budget to avoid repeatedly consuming review capacity for a
    /// persistently unproductive reviewer.
    pub fn count_recent_uninformative_pr_review_executions(
        &self,
        work_item_id: &str,
        since_epoch_secs: i64,
    ) -> Result<i64> {
        let conn = self.connect()?;
        let dead = crate::review_verdicts::dead_pr_review_attempt_sql("we");
        let sql = format!(
            "SELECT COUNT(*) FROM work_executions we
             WHERE we.work_item_id = ?1
               AND we.kind = 'pr_review'
               AND we.terminal_cause IS NULL
               AND CAST(we.created_at AS INTEGER) >= ?2
               AND {dead}"
        );
        conn.query_row(&sql, params![work_item_id, since_epoch_secs], |row| row.get(0))
            .map_err(Into::into)
    }

    /// Return the attempts counted by
    /// [`Self::count_recent_uninformative_pr_review_executions`] for an
    /// operator-facing churn attention item.
    pub fn list_recent_uninformative_pr_review_execution_ids(
        &self,
        work_item_id: &str,
        since_epoch_secs: i64,
    ) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let dead = crate::review_verdicts::dead_pr_review_attempt_sql("we");
        let sql = format!(
            "SELECT we.id FROM work_executions we
             WHERE we.work_item_id = ?1
               AND we.kind = 'pr_review'
               AND we.terminal_cause IS NULL
               AND CAST(we.created_at AS INTEGER) >= ?2
               AND {dead}
             ORDER BY we.created_at DESC, we.id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![work_item_id, since_epoch_secs], |row| row.get::<_, String>(0))?;
        collect_rows(rows)
    }

    pub fn list_executions(&self, work_item_id: Option<&str>) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        if let Some(work_item_id) = work_item_id {
            // Execution history is diagnostic-only. An archived revision is
            // tombstoned from active lists but must retain inspectable
            // provenance and execution context through `task show`.
            let _ = product_id_for_work_item_including_deleted(&conn, work_item_id)?;
            let mut stmt = conn.prepare(
                "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                        cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                        created_at, started_at, finished_at,
                        pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
                 FROM work_executions
                 WHERE work_item_id = ?1
                 ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([work_item_id], map_execution)?;
            let mut executions = collect_rows(rows)?;
            executions.extend(review_guide_executions_for_task(&conn, work_item_id)?);
            executions.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
            return Ok(executions);
        }

        let mut stmt = conn.prepare(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
             FROM work_executions
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_execution)?;
        collect_rows(rows)
    }

    /// List all executions for `chain_root_id` plus every revision task in
    /// its chain. Results are ordered chronologically (created_at ASC, id
    /// ASC) across all tasks so the caller sees a unified history.
    pub fn list_executions_for_chain(&self, chain_root_id: &str) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let revision_ids = collect_chain_revision_ids(&conn, chain_root_id)?;
        let mut all_ids = vec![chain_root_id.to_owned()];
        all_ids.extend(revision_ids);

        let mut all_executions = Vec::new();
        for task_id in &all_ids {
            let mut stmt = conn.prepare(
                "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                        cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                        created_at, started_at, finished_at,
                        pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
                 FROM work_executions
                 WHERE work_item_id = ?1",
            )?;
            let rows = stmt.query_map([task_id], map_execution)?;
            all_executions.extend(collect_rows(rows)?);
        }
        // A review-guide series' `root_task_id` always resolves to the chain
        // root, never an individual revision task, so this can only ever
        // match once — look it up outside the loop rather than once per
        // chain member.
        all_executions.extend(review_guide_executions_for_task(&conn, chain_root_id)?);
        all_executions.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        Ok(all_executions)
    }

    /// Refuse non-task launch targets with an actionable parent command.
    /// A guide launch alone cannot request the pre-merge review it describes.
    pub fn validate_manual_launch_target(&self, id: &str) -> Result<()> {
        let execution = if id.starts_with("exec_") {
            Some(self.get_execution(id)?)
        } else {
            None
        };
        let item = execution.as_ref().map_or(id, |e| e.work_item_id.as_str());
        if item.starts_with("prgc_") {
            let command = self.launch_command_for(item)?.unwrap_or_default();
            bail!("{item} is a review guide, not a pre-merge review request; start its parent review with `{command}`");
        }
        if execution.is_some() {
            bail!("{id} is an execution id, not a work item id; run `bossctl agents launch {item}` instead");
        }
        Ok(())
    }

    /// The CLI command that explicitly starts `id`, or `None` when no
    /// command the engine accepts starts it. An answer-agent comment starts
    /// through `agents launch <cmt_ id>`; a review guide starts through its
    /// parent task.
    pub fn launch_command_for(&self, id: &str) -> Result<Option<String>> {
        if !id.starts_with("prgc_") {
            return Ok(Some(format!("bossctl agents launch {id}")));
        }
        let capture = self
            .get_pr_review_guide_comparison_by_id(id)?
            .ok_or_else(|| anyhow::anyhow!("unknown review guide item: {id}"))?;
        let conn = self.connect()?;
        let pr_url = query_task(&conn, &capture.root_task_id)?.and_then(|task| task.pr_url);
        Ok(Some(parent_review_command(
            &conn,
            &capture.root_task_id,
            pr_url.as_deref(),
        )?))
    }

    /// An absent execution is distinct from a failed database read.
    pub fn find_execution(&self, id: &str) -> Result<Option<WorkExecution>> {
        let conn = self.connect()?;
        query_execution(&conn, id)
    }

    pub fn get_execution(&self, id: &str) -> Result<WorkExecution> {
        let conn = self.connect()?;
        query_execution(&conn, id).require("execution", id)
    }

    /// Stamp `work_executions.force_launched`: this execution, or the run
    /// whose answered question minted it, was admitted by an explicit
    /// OperatorForced launch (`bossctl agents launch`, an answered-question
    /// launch, or the drain admitting persisted operator-forced admission).
    /// Answered-question resumes of a stamped run may bypass an operator
    /// pause. Idempotent.
    pub fn mark_execution_force_launched(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        mark_execution_force_launched_in(&conn, execution_id)?;
        Ok(())
    }

    /// Whether `execution_id` carries force-launch lineage; see
    /// [`Self::mark_execution_force_launched`]. `false` for an unknown id.
    pub fn execution_force_launched(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(execution_force_launched_in(&conn, execution_id)?)
    }

    /// The host selected for the most recent execution attempt, or `None`
    /// before host selection or for a pre-migration row. Lease release,
    /// transient recovery and execution coordination use this to route
    /// host-specific operations, treating an absent value as local.
    pub fn execution_host_id(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let host: Option<Option<String>> = conn
            .query_row(
                "SELECT host_id FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(host.flatten())
    }

    /// Record the scheduler-selected host of a not-yet-started execution so a
    /// pre-start failure can be attributed to the host that produced it. The
    /// run-start write stores the same value later. Every selection is
    /// recorded, local included and overwriting an earlier retry's host, so the
    /// value always names the host of the most recent attempt.
    pub fn record_pre_start_host(&self, execution_id: &str, host_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE work_executions SET host_id = ?2 WHERE id = ?1 AND started_at IS NULL",
            params![execution_id, host_id],
        )?;
        if updated > 0 {
            let roots = crate::review_recovery_eligibility::item_and_guide_roots_for_execution_sql("?1");
            let due = crate::review_recovery_eligibility::dispatch_failed_review_due_sql("tasks.id");
            crate::task_status_audit::execute(
                &conn,
                "record_pre_start_host_dispatch_failure_clear",
                "engine",
                &format!(
                    "UPDATE tasks
                 SET dispatch_failed_reason = NULL,
                     dispatch_failed_error  = NULL,
                     dispatch_failed_at     = NULL
                 WHERE id IN ({roots})
                   AND dispatch_failed_reason IS NOT NULL
                   AND NOT ({due})"
                ),
                params![execution_id],
            )?;
        }
        Ok(())
    }

    /// Kind of the newest non-progression execution on `work_item_id`, including
    /// review-guide executions whose series root is that item.
    pub fn latest_non_progression_execution_kind(&self, work_item_id: &str) -> Result<Option<ExecutionKind>> {
        let conn = self.connect()?;
        let ids = crate::review_recovery_eligibility::item_and_guide_execution_ids_sql("?1");
        let kind: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT kind FROM work_executions
                     WHERE id IN ({ids}) AND kind <> 'progression'
                     ORDER BY created_at DESC, id DESC LIMIT 1"
                ),
                [work_item_id],
                |row| row.get(0),
            )
            .optional()?;
        kind.map(|kind| kind.parse().map_err(|err: String| anyhow::anyhow!(err)))
            .transpose()
    }

    /// Return true if `execution` is a stale prior occupant of a reused
    /// (warm-cached) cube workspace: another live (`running` /
    /// `waiting_human`) execution now claims the same `cube_workspace_id`
    /// and is more recent (by `created_at`, then `id`, matching the
    /// dispatch-ordering convention).
    ///
    /// Used by the completion handler to ignore Stop events that leaked
    /// from a stale `boss-event` hook registration left in a re-leased
    /// workspace (see `boss_engine::worker_setup::purge_leaked_worker_hooks`).
    /// Without this guard a stale Stop could mis-attribute completion to
    /// the wrong run or release the live run's re-leased workspace. The
    /// newest execution is never its own predecessor, so its own Stop
    /// still finalizes it.
    pub fn execution_superseded_in_workspace(&self, execution: &WorkExecution) -> Result<bool> {
        let Some(workspace_id) = execution.cube_workspace_id.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        let conn = self.connect()?;
        let newest_live: Option<String> = conn
            .query_row(
                "SELECT id FROM work_executions
                 WHERE cube_workspace_id = ?1
                   AND status IN ('running', 'waiting_human')
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                rusqlite::params![workspace_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(matches!(newest_live, Some(id) if id != execution.id))
    }

    /// Find the most recent `orphaned` execution for a work item that has
    /// no `pr_url` set. Used by the coordinator's `recovery_patch_for_resume`
    /// to locate the dead execution whose saved recovery patch (if any)
    /// should be replayed, or whose workspace should be re-leased dirty for
    /// in-place recovery.
    ///
    /// Returns `None` when:
    ///   - the work item has no prior executions,
    ///   - all prior executions are non-orphaned (completed, failed, etc.), or
    ///   - the latest orphaned execution already has `pr_url` set (that
    ///     case is handled by the existing `task.pr_url` resume path).
    ///
    /// The `current_execution_id` is excluded so the caller doesn't
    /// accidentally match the execution that's currently being dispatched.
    pub fn get_prior_orphaned_execution(
        &self,
        work_item_id: &str,
        current_execution_id: &str,
    ) -> Result<Option<WorkExecution>> {
        let conn = self.connect()?;
        // Find the single *latest* orphan regardless of `pr_url`, not the
        // latest pr-less one — if that latest orphan already has a `pr_url`,
        // the search stops there (the `task.pr_url` resume path owns it) and
        // must not fall through to an older, superseded pr-less orphan.
        let latest_orphan: Option<WorkExecution> = conn
            .query_row(
                "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                        cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                        created_at, started_at, finished_at,
                        pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
                 FROM work_executions
                 WHERE work_item_id = ?1
                   AND id != ?2
                   AND status = 'orphaned'
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                rusqlite::params![work_item_id, current_execution_id],
                map_execution,
            )
            .optional()?;
        Ok(latest_orphan.filter(|orphan| orphan.pr_url.is_none()))
    }

    /// Return the most recent `running` or `waiting_human` execution for
    /// `work_item_id`, excluding `exclude_id`. Used by the double-spawn
    /// guard in the coordinator: before spawning, if another execution is
    /// already live, the new one is redundant and should be abandoned
    /// without starting a worker. Progression observers only block another
    /// progression run; they never replace the item's own work.
    pub fn get_live_execution_for_work_item(
        &self,
        work_item_id: &str,
        exclude_id: &str,
    ) -> Result<Option<WorkExecution>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
             FROM work_executions
             WHERE work_item_id = ?1
               AND id != ?2
               AND (kind != 'progression' OR EXISTS (
                   SELECT 1 FROM work_executions scheduled
                   WHERE scheduled.id = ?2 AND scheduled.kind = 'progression'
               ))
               AND status IN ('running', 'waiting_human')
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            rusqlite::params![work_item_id, exclude_id],
            map_execution,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Return a live (`running` / `waiting_human`) execution belonging to
    /// ANY *other* work item in the same revision chain as `work_item_id` —
    /// the chain root (the task that owns the PR) plus every revision
    /// descendant of that root. Returns `None` when no other chain member
    /// is live.
    ///
    /// This is the per-PR single-writer guard. Every task in a revision
    /// chain shares the chain root's PR branch, and cube co-locates same-PR
    /// workers on ONE shared jj backing store; two live executions anywhere
    /// in the chain therefore rebase/rewrite each other's commits: a conflict-resolution
    /// revision can rebase the stack out from under a still-live
    /// implementation resume. Unlike
    /// [`Self::get_live_execution_for_work_item`], which keys on a single
    /// `work_item_id` and so cannot see a sibling revision's (or the chain
    /// root's) live worker, this walks the whole chain.
    ///
    /// The work item itself is excluded from the scan — the same-work-item
    /// "is this exact task already being worked?" question is answered by
    /// [`Self::get_live_execution_for_work_item`]; this answers the broader
    /// "is anything ELSE on this PR live?". For a work item with no revision
    /// chain (a chore with no revisions, an automation, a product/project)
    /// the chain collapses to the work item itself, so this returns `None`
    /// and the behaviour is identical to the historical per-work-item guard.
    pub fn live_execution_elsewhere_in_chain(&self, work_item_id: &str) -> Result<Option<WorkExecution>> {
        Ok(self
            .live_executions_elsewhere_in_chain(work_item_id)?
            .into_iter()
            .next())
    }

    /// Apply the optional one-shot `merge_order` dispatch stagger to a
    /// `ready` execution, returning `Some(not_before_epoch)` when a stagger was
    /// stamped (the caller should skip dispatching it this round) or `None`
    /// when the execution does not qualify (dispatch proceeds normally).
    ///
    /// This is the enforcement half of the non-blocking merge-sequencing
    /// relation (design Layer 3 / direction 2): a `merge_order` edge never
    /// gates dispatch, but for the **highest-overlap pairs** an operator may
    /// opt into a small bounded offset so two edit-overlapping siblings don't
    /// start (and therefore diff) at exactly the same time. An execution for
    /// work item X qualifies iff:
    ///
    ///   - `stagger_secs > 0` (opt-in; the config loader clamps it to
    ///     `boss_engine::config::MAX_MERGE_ORDER_STAGGER_SECS`), and
    ///   - X is the **later** side of a `merge_order` pairing (the `dependent`
    ///     end of the edge — the canonical "second" task; we only ever stagger
    ///     one deterministic member of a pair, never both), and
    ///   - a **first**-side peer is still in flight (status not `done` /
    ///     `archived`) so the two would genuinely run concurrently, and
    ///   - this execution was **never staggered before**
    ///     (`dispatch_not_before IS NULL`) — a strict one-shot, so it never
    ///     re-delays and never contends with the pre-start-failure / transient
    ///     backoff paths that stamp the same column.
    ///
    /// On qualification it stamps `dispatch_not_before = now + stagger_secs`,
    /// which makes the row invisible to [`Self::list_ready_executions`] until
    /// the window elapses; the scheduler heartbeat re-kicks it afterward.
    /// **Never a block and never waits for a merge** — a bounded offset only.
    pub fn maybe_stagger_merge_order_dispatch(
        &self,
        execution_id: &str,
        work_item_id: &str,
        stagger_secs: u64,
    ) -> Result<Option<i64>> {
        if stagger_secs == 0 {
            return Ok(None);
        }
        let conn = self.connect()?;
        // Only the canonical "later" side of a pairing is eligible.
        let later_peers: Vec<deps::MergeOrderSibling> = deps::merge_order_siblings(&conn, work_item_id)?
            .into_iter()
            .filter(|s| s.work_item_is_later)
            .collect();
        if later_peers.is_empty() {
            return Ok(None);
        }
        // Require at least one first-side peer still in flight, so we only pay
        // the offset when there is real concurrency to break up.
        let mut first_in_flight = false;
        for peer in &later_peers {
            let status = deps::lookup_work_item_status(&conn, &peer.sibling_id)?;
            if matches!(status.as_deref(), Some(s) if s != "done" && s != "archived") {
                first_in_flight = true;
                break;
            }
        }
        if !first_in_flight {
            return Ok(None);
        }
        // One-shot guard: only a `ready`/`claimed` row that has never been
        // deferred. The drain loop CAS's `ready → claimed` before this gate,
        // so a `status = 'ready'` predicate would silently never stagger.
        let current: Option<Option<String>> = conn
            .query_row(
                "SELECT dispatch_not_before FROM work_executions WHERE id = ?1 AND status IN ('ready', 'claimed')",
                params![execution_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?;
        match current {
            Some(None) => {}                  // ready/claimed and never deferred → eligible
            Some(Some(_)) => return Ok(None), // already deferred once
            None => return Ok(None),          // not a ready/claimed row (raced away)
        }
        let not_before = boss_engine_utils::epoch_time::now_epoch_secs() + stagger_secs as i64;
        let updated = conn.execute(
            "UPDATE work_executions
             SET dispatch_not_before = ?2, dispatch_not_before_source = 'not_before'
             WHERE id = ?1 AND status IN ('ready', 'claimed') AND dispatch_not_before IS NULL",
            params![execution_id, not_before.to_string()],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        Ok(Some(not_before))
    }

    /// Every work item in the same revision chain as `work_item_id`,
    /// chain-root first, INCLUDING `work_item_id` itself and tombstoned
    /// members (see [`chain_member_ids_on`] for the tombstone rationale).
    ///
    /// Exposed for the in-flight dispatch registry
    /// (`boss_engine::dispatch_inflight`), which must answer "is this chain
    /// already being dispatched" against reservations held in memory rather
    /// than rows in `work_executions`. Dispatch liveness is only visible in
    /// the DB once `start_execution_run_on_host` commits, so the registry —
    /// not this table — is the source of truth for the window between a
    /// drain pass deciding to dispatch and the run actually starting.
    pub fn chain_member_ids(&self, work_item_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        chain_member_ids_on(&conn, work_item_id)
    }

    /// Return EVERY live (`running` / `waiting_human`) execution belonging to
    /// ANY *other* work item in the same revision chain as `work_item_id` —
    /// not just the first one encountered. See
    /// [`Self::live_execution_elsewhere_in_chain`] for the chain-walk
    /// rationale and the tombstone-inclusive note; that method is now a thin
    /// "first result" wrapper around this one.
    ///
    /// Callers that need to decide "is EVERY live sibling a review" (as
    /// opposed to "is there at least one live sibling") must use this rather
    /// than the singular form: `member_ids` walks the chain root-first, so
    /// the singular form can return a root `pr_review` while masking a live
    /// writer further down the chain — exactly the gap that let a
    /// root-review bypass wrongly co-dispatch a second writer alongside a
    /// still-live descendant writer.
    pub fn live_executions_elsewhere_in_chain(&self, work_item_id: &str) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let member_ids = chain_member_ids_on(&conn, work_item_id)?;
        let mut live_executions = Vec::new();
        for member_id in &member_ids {
            if member_id == work_item_id {
                continue;
            }
            let live: Option<WorkExecution> = conn
                .query_row(
                    "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                            cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                            created_at, started_at, finished_at,
                            pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
                     FROM work_executions
                     WHERE work_item_id = ?1
                       AND status IN ('running', 'waiting_human')
                     ORDER BY created_at DESC, id DESC
                     LIMIT 1",
                    rusqlite::params![member_id],
                    map_execution,
                )
                .optional()?;
            if let Some(live) = live {
                live_executions.push(live);
            }
        }
        Ok(live_executions)
    }

    /// Executions of the PR's whole chain (the root and every revision,
    /// including `work_item_id` itself) that may be writing the PR branch
    /// right now: status `claimed`, `running` or `waiting_human`, and not
    /// a kind whose `never_writes_pr_branch()` contract forbids branch writes.
    ///
    /// The engine's own rebases (the conflict ladder's rung 1 and rung 0 push
    /// and the speculative no-push rebase) rewrite the PR branch's commits in
    /// the shared jj store. A live writer's workspace shares that store and
    /// follows rewrites concurrently, so the two sides race. Callers defer
    /// the engine rebase while this returns anything; the live writer owns
    /// the branch until it finishes.
    pub fn live_writers_in_chain(&self, work_item_id: &str) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let member_ids = chain_member_ids_on(&conn, work_item_id)?;
        let mut writers = Vec::new();
        for member_id in &member_ids {
            let mut statement = conn.prepare(
                "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                        cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                        created_at, started_at, finished_at,
                        pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition, completion_source
                 FROM work_executions
                 WHERE work_item_id = ?1
                   AND status IN ('claimed', 'running', 'waiting_human')
                 ORDER BY created_at DESC, id DESC",
            )?;
            let rows = statement.query_map(rusqlite::params![member_id], map_execution)?;
            for row in rows {
                let execution = row?;
                if !execution.kind.never_writes_pr_branch() {
                    writers.push(execution);
                }
            }
        }
        Ok(writers)
    }

    /// Mark an execution `abandoned` without touching any other
    /// execution or task state. Used by the double-spawn guard to
    /// discard a redundant `ready` execution before it ever reaches
    /// `start_execution_run`.
    pub fn mark_execution_redundant(&self, execution_id: &str) -> Result<()> {
        self.mark_execution_redundant_impl(execution_id, None)
    }

    /// Like [`Self::mark_execution_redundant`], and stamps cancellation source,
    /// actor, and reason on the same `UPDATE`. Existing callers keep writing
    /// unattributed rows until they migrate.
    pub fn mark_execution_redundant_with_provenance(
        &self,
        execution_id: &str,
        provenance: boss_protocol::CancelProvenance,
    ) -> Result<()> {
        self.mark_execution_redundant_impl(execution_id, Some(&provenance))
    }

    fn mark_execution_redundant_impl(
        &self,
        execution_id: &str,
        provenance: Option<&boss_protocol::CancelProvenance>,
    ) -> Result<()> {
        let mut connection = self.connect()?;
        let conn = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let existing = query_execution(&conn, execution_id)?;
        let now = now_string();
        let updated = match &existing {
            Some(existing) if !existing.status.is_terminal() => crate::task_status_audit::abandon(
                &conn,
                crate::task_status_audit::abandon_cause::REDUNDANT_DUPLICATE,
                "UPDATE work_executions
                 SET status = 'abandoned',
                     finished_at = COALESCE(finished_at, ?2),
                     cancel_source = ?3,
                     cancel_actor = ?4,
                     cancel_reason = ?5
                 WHERE id = ?1",
                rusqlite::params![
                    execution_id,
                    now,
                    provenance.map(|p| p.source.as_str()),
                    provenance.map(|p| p.actor.as_str()),
                    provenance.map(|p| p.reason.as_str())
                ],
            )?,
            _ => 0,
        };
        if updated > 0 {
            let existing = existing.expect("updated > 0 implies existing was Some and non-terminal");
            tracing::warn!(
                execution_id = %execution_id,
                work_item_id = %existing.work_item_id,
                from_status = %existing.status,
                to_status = "abandoned",
                source = ?provenance.map(|p| p.source),
                actor = ?provenance.map(|p| &p.actor),
                reason = provenance.map(|p| p.reason.as_str()).unwrap_or("redundant duplicate execution"),
                "execution terminalized: mark redundant",
            );
            if let Some(provenance) = provenance {
                stage_doomed_audit_only(
                    &mut pending,
                    &[DoomedExecution::new(
                        execution_id,
                        &existing.work_item_id,
                        existing.status.as_str(),
                    )],
                    &ExecutionStatus::Abandoned,
                    provenance,
                );
            }
            stage_execution_terminal(&mut pending, &conn, execution_id, &existing.work_item_id)?;
        }
        self.commit_pending(conn, pending)?;
        Ok(())
    }

    /// Atomically move a `ready` or `claimed` execution back to
    /// `waiting_dependency` when the dispatcher discovers at dispatch time
    /// that the work item is still gated by an unmet prereq. A no-op
    /// (returns `false`) when the execution is in any other status — it may
    /// have been promoted or settled by a concurrent path. Returns `true`
    /// when the row was actually updated.
    pub fn downgrade_ready_to_waiting_dependency(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions
             SET status = 'waiting_dependency'
             WHERE id = ?1
               AND status IN ('ready', 'claimed')",
            rusqlite::params![execution_id],
        )?;
        Ok(affected > 0)
    }

    /// Restore a refused board launch only while it is still queued. A
    /// concurrent drain's claimed row must retain its spawn window.
    pub fn restore_ready_to_waiting_dependency(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE work_executions SET status = 'waiting_dependency' WHERE id = ?1 AND status = 'ready'",
            rusqlite::params![execution_id],
        )? > 0)
    }

    /// Record `reason` as this `ready` execution's current dispatch-wait
    /// defer reason (`chain_serialized`, `pool_exhausted`, ...), mirroring
    /// the reason already logged to `dispatch_events` at the same call
    /// site. Only stamps `dispatch_wait_since` when the reason is new
    /// (previously `NULL` or a different reason) so it reflects the start
    /// of the *current* wait, not the most recent drain pass that found
    /// the same blocker still in place. Used by the kanban card to render
    /// the real wait cause instead of a generic "Waiting for a slot" (see
    /// module docs on [`Self::live_execution_elsewhere_in_chain`] for the
    /// `chain_serialized` incident this surfaces).
    pub fn set_dispatch_wait_reason(&self, execution_id: &str, reason: &str) -> Result<()> {
        self.set_dispatch_wait_with_blocker(execution_id, reason, None)
            .map(|_| ())
    }

    pub fn set_dispatch_wait_with_blocker(
        &self,
        execution_id: &str,
        reason: &str,
        blocker_id: Option<&str>,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        let changed = conn.execute(
            "UPDATE work_executions
             SET dispatch_wait_since = CASE
                     WHEN dispatch_wait_reason IS ?2 AND dispatch_wait_blocker_id IS ?4 THEN dispatch_wait_since
                     ELSE ?3
                 END,
                 dispatch_wait_reason = ?2,
                 dispatch_wait_blocker_id = ?4
             WHERE id = ?1 AND (dispatch_wait_reason IS NOT ?2 OR dispatch_wait_blocker_id IS NOT ?4)",
            rusqlite::params![execution_id, reason, now, blocker_id],
        )?;
        Ok(changed > 0)
    }

    /// Clear `dispatch_wait_reason` / `dispatch_wait_since` — called the
    /// moment an execution claims a worker slot (or otherwise leaves the
    /// deferred-ready state) so a stale reason doesn't linger once
    /// dispatch has actually succeeded.
    pub fn clear_dispatch_wait_reason(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE work_executions
             SET dispatch_wait_reason = NULL,
                 dispatch_wait_since = NULL,
                 dispatch_wait_blocker_id = NULL
             WHERE id = ?1",
            rusqlite::params![execution_id],
        )?;
        Ok(())
    }

    /// Retire a `revision_implementation` execution that turned out to be
    /// unnecessary before it was ever dispatched: the merge-conflict fix
    /// vehicle's linked `conflict_resolutions` ledger row already
    /// transitioned to `succeeded` (the periodic merge-poller sweep found
    /// the bound PR mergeable again — see `conflict_watch::on_resolved`) in
    /// the window between this execution being queued and a worker slot
    /// becoming available. Spawning a worker here would just have it
    /// discover "nothing to do" and become the produce-a-PR nudge loop this
    /// method exists to prevent (see the `nudge_breaker` module doc).
    ///
    /// Marks the execution `abandoned` (mirrors [`Self::mark_execution_redundant`])
    /// and advances the revision task itself to `in_review` — the same
    /// terminal state a normal successful revision completion reaches via
    /// `record_worker_pr_completion` — so the task leaves the Doing/Backlog
    /// column instead of stranding there with no live worker. A revision
    /// this early in dispatch (never actually leased a workspace) is
    /// typically still `todo` — it only flips to `active` once a worker
    /// starts running — so the WHERE guard accepts either; a task a human
    /// (or a concurrent path) already moved to `blocked`/`in_review`/a
    /// terminal status is left alone. Returns `true` iff the task actually
    /// transitioned; the execution abandon always applies (best-effort,
    /// WHERE-guarded on `status IN ('ready', 'claimed')` so a drain-loop
    /// claim is retired with the unused spawn rather than left hanging).
    pub fn retire_stale_revision_before_dispatch(&self, execution_id: &str, task_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_string();
        // The abandonment and the task's move to `in_review` are one operation.
        let operation = crate::task_status_audit::begin_operation(&tx)?;
        let execution_rows = crate::task_status_audit::abandon(
            &tx,
            crate::task_status_audit::abandon_cause::STALE_REVISION_RETIRED,
            "UPDATE work_executions
             SET status = 'abandoned',
                 finished_at = COALESCE(finished_at, ?2)
             WHERE id = ?1
               AND status IN ('ready', 'claimed')",
            params![execution_id, now],
        )?;
        let mut pending = PendingEvents::new();
        if execution_rows > 0 {
            stage_execution_terminal(&mut pending, &tx, execution_id, task_id)?;
        }
        let task_rows = crate::task_status_audit::execute(
            &tx,
            "retire_stale_revision_before_dispatch",
            "engine",
            "UPDATE tasks
                SET status             = 'in_review',
                    updated_at         = ?2,
                    last_status_actor  = 'engine',
                    blocked_reason     = NULL,
                    blocked_attempt_id = NULL
              WHERE id = ?1
                AND status IN ('todo', 'active')",
            params![task_id, now],
        )?;
        operation.end()?;
        if task_rows > 0 {
            cascade_dependents_after_prereq_status_change(&mut pending, &tx, task_id, "in_review", &now)?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(task_rows > 0)
    }

    /// Find a *stale* cube lease that the engine recorded against
    /// `workspace_id` and that is safe to force-release before a
    /// resume re-leases the same workspace.
    ///
    /// This closes the lease-reclaim half of the UI-crash recovery
    /// path (issue #962, the "mono-agent-003" scenario). When the app
    /// crashes, the dead worker's execution is marked `orphaned` but
    /// its cube workspace lease is intentionally left intact so the
    /// resume worker can recover the in-flight jj checkout via
    /// `cube workspace lease --prefer <workspace>`. The problem: cube
    /// still sees that workspace as `leased` to the dead execution, so
    /// the `--prefer` lease is refused and the hard-prefer resume fails
    /// outright -- silently stranding the local work. The dispatcher
    /// must therefore reclaim the dead lease first.
    ///
    /// Safety: returns `Some(lease_id)` **only** when the lease the
    /// caller observed cube holding (`current_lease_id`) is recorded in
    /// the engine's own `work_executions` table against a now-*terminal*
    /// execution for `workspace_id`, AND no live (`running` /
    /// `waiting_human`) execution currently claims that workspace. This
    /// guarantees we never force-release a lease backing a genuinely
    /// live worker -- only one whose owning execution the engine has
    /// already reaped. Returns `None` (do not reclaim) otherwise.
    pub fn stale_lease_to_reclaim_for_workspace(
        &self,
        workspace_id: &str,
        current_lease_id: &str,
    ) -> Result<Option<String>> {
        if workspace_id.is_empty() || current_lease_id.is_empty() {
            return Ok(None);
        }
        let conn = self.connect()?;

        // Never reclaim while a live execution still claims the
        // workspace -- that lease is legitimately in use.
        let live_holder: Option<String> = conn
            .query_row(
                "SELECT id FROM work_executions
                 WHERE cube_workspace_id = ?1
                   AND status IN ('running', 'waiting_human')
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                rusqlite::params![workspace_id],
                |row| row.get(0),
            )
            .optional()?;
        if live_holder.is_some() {
            return Ok(None);
        }

        // The lease cube reports holding the workspace must match a
        // terminal execution row the engine recorded against this same
        // workspace. Matching on both the lease id and the workspace id
        // ensures we only reclaim the dead worker's own lease, not an
        // unrelated one that happens to occupy the slot.
        let terminal_owner: Option<String> = conn
            .query_row(
                "SELECT id FROM work_executions
                 WHERE cube_workspace_id = ?1
                   AND cube_lease_id = ?2
                   AND status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                rusqlite::params![workspace_id, current_lease_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(terminal_owner.map(|_| current_lease_id.to_owned()))
    }
}

// Shared ownership relation for task-scoped execution rows and host metadata.
const REVIEW_GUIDE_EXECUTIONS_FOR_TASK_FROM: &str = "FROM work_executions we
         WHERE we.kind = 'pr_review_guide' AND we.owner_task_id = ?1";

/// Executions whose `kind` is `pr_review_guide` and whose stored
/// `work_executions.owner_task_id` is `task_id`. A review-guide execution's
/// own `work_item_id` is the comparison id (`prgc_…`), not `task_id`, so
/// the plain `WHERE work_item_id = ?1` queries in [`WorkDb::list_executions`]
/// and [`WorkDb::list_executions_for_chain`] never see it; both union this
/// in per requested task so a review-guide run appears alongside the task/PR
/// it reviewed instead of being reachable only by its opaque comparison id.
/// The owner is written when the guide execution is created and survives
/// source retention deleting the comparison. Each returned row's
/// `owning_task_id` is set to `task_id` for the caller's display grouping —
/// the row's own `work_item_id` is left untouched as the comparison id,
/// which remains the run's correct owner for dedup and finalize lookups.
fn review_guide_executions_for_task(conn: &Connection, task_id: &str) -> Result<Vec<WorkExecution>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT we.id, we.work_item_id, we.kind, we.status, we.repo_remote_url, we.cube_repo_id, we.cube_lease_id,
                we.cube_workspace_id, we.workspace_path, we.priority, we.preferred_workspace_id,
                we.created_at, we.started_at, we.finished_at,
                we.pre_start_failure_count, we.dispatch_not_before, we.pr_url, we.pr_head_before, we.prefer_is_soft, we.worker_branch_prefix, we.transient_failure_count, we.allow_dirty, we.branch_naming, we.dispatch_wait_reason, we.dispatch_wait_since, we.driver_runtime_state, we.driver, we.model, we.effort_level, we.pr_head_after, we.last_error, we.superseded_by_pr, we.host_id, we.dispatch_wait_blocker_id, we.created_via, we.launch_failed, we.force_launched, we.operator_forced_admission, we.progression_disposition, we.completion_source
         {REVIEW_GUIDE_EXECUTIONS_FOR_TASK_FROM}",
    ))?;
    let rows = stmt.query_map([task_id], map_execution)?;
    let mut executions = collect_rows(rows)?;
    for execution in &mut executions {
        execution.owning_task_id = Some(task_id.to_owned());
    }
    Ok(executions)
}

/// Walk `work_item_id`'s revision chain and return every member id,
/// chain-root first, including `work_item_id` itself.
///
/// Tombstone-inclusive: `block_pending_revisions_on_parent_close` archives
/// *and* tombstones a WIP revision in the same transaction that the merge
/// poller detects the merge, but its execution isn't force-released until the
/// poller's next step. A tombstone-filtered walk could miss that still-live
/// execution during this window and let a second worker start on the same PR
/// branch.
fn chain_member_ids_on(conn: &Connection, work_item_id: &str) -> Result<Vec<String>> {
    let root_id = chain_root(conn, work_item_id)?;
    let mut member_ids = Vec::with_capacity(4);
    member_ids.push(root_id.clone());
    member_ids.extend(collect_chain_revision_ids_including_deleted(conn, &root_id)?);
    Ok(member_ids)
}

/// Connection-level half of [`WorkDb::mark_execution_force_launched`].
pub(crate) fn mark_execution_force_launched_in(conn: &Connection, execution_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE work_executions SET force_launched = 1 WHERE id = ?1",
        [execution_id],
    )?;
    Ok(())
}

/// Connection-level half of [`WorkDb::execution_force_launched`], shared with
/// the answered-question restart that reads it inside its own transaction.
pub(crate) fn execution_force_launched_in(conn: &Connection, execution_id: &str) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT force_launched FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some_and(|flag| flag != 0))
}

/// The command that explicitly starts the pre-merge review of `root`.
///
/// With a nonterminal execution on the root, `agents launch` runs it. With
/// none (a review that was never admitted), launching the root would only
/// hit the bound-PR refusal, so the explicit review-admission verb is named.
pub(crate) fn parent_review_command(conn: &Connection, root: &str, pr_url: Option<&str>) -> Result<String> {
    let live =
        query_latest_execution_for_work_item(conn, root)?.is_some_and(|execution| !execution.status.is_terminal());
    if !live && let Some((owner, repo, number)) = pr_url.and_then(boss_github::pr_url::parse_pr_url_parts) {
        return Ok(format!("bossctl review start --pr {number} --repo {owner}/{repo}"));
    }
    Ok(format!("bossctl agents launch {root}"))
}

/// The members of `ids` whose head a live pre-merge review batch still
/// covers, read with one statement. `roots` maps each id to its chain root
/// (see [`chain_roots`]); an id absent from it is its own root.
pub(crate) fn live_pre_merge_batch_holds_among<S: AsRef<str>>(
    conn: &Connection,
    ids: &[S],
    roots: &HashMap<String, String>,
) -> Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let pairs: Vec<[&str; 2]> = ids
        .iter()
        .map(|id| {
            let id = id.as_ref();
            [id, roots.get(id).map_or(id, String::as_str)]
        })
        .collect();
    let mut stmt = conn.prepare(
        r#"SELECT pair.value ->> 0 FROM json_each(?1) pair
           WHERE EXISTS (
               SELECT 1 FROM pr_review_batches b
               WHERE b.cycle_root_id = pair.value ->> 1 AND b.phase = 'pre_merge'
                 AND b.status NOT IN ('completed', 'failed')
                 AND (SELECT COALESCE(NULLIF(we.pr_head_after, ''), b.target_sha)
                      FROM work_executions we
                      WHERE we.work_item_id = pair.value ->> 0 AND we.kind != 'pr_review'
                      ORDER BY we.finished_at DESC, we.id DESC LIMIT 1) = b.target_sha
           )"#,
    )?;
    let held = stmt
        .query_map([serde_json::to_string(&pairs)?], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(held)
}

/// Latest review attempts owned by review recovery, shared with wait classification.
pub(crate) fn review_recovery_holds_sql(item: &str) -> String {
    let unproductive_completed = crate::review_verdicts::unproductive_completed_pr_review_sql();
    format!(
        r#"EXISTS (
               SELECT 1 FROM work_executions we
               WHERE we.work_item_id = {item}
                 AND we.kind = 'pr_review'
                 AND (
                     we.status IN ('orphaned', 'abandoned', 'failed', 'cancelled')
                     OR {unproductive_completed}
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM work_executions we2
                     WHERE we2.work_item_id = {item}
                       AND we2.kind = 'pr_review'
                       AND (we2.created_at > we.created_at
                            OR (we2.created_at = we.created_at AND we2.id > we.id))
                 )
           )"#
    )
}

/// The members of `ids` that review handling owns rather than the orphan
/// sweep: a delivered primary PR or completed revision
/// ([`crate::dispatch_admission::delivered_or_completed`]) or a live review
/// batch ([`live_pre_merge_batch_holds_among`]). Three statements however many ids.
pub(crate) fn review_handling_holds<S: AsRef<str>>(conn: &Connection, ids: &[S]) -> Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut held = crate::dispatch_admission::delivered_or_completed_among(conn, ids)?;
    let roots = chain_roots(conn, ids)?;
    held.extend(live_pre_merge_batch_holds_among(conn, ids, &roots)?);
    Ok(held)
}

/// The SQL half of the orphan sweep's candidate walk: everything
/// [`orphan_active_candidates`] decides except the review-handling holds.
/// `only` restricts the walk to the named items and drives it from them.
pub(crate) fn orphan_active_sql_candidates<S: AsRef<str>>(
    conn: &Connection,
    cutoff: i64,
    only: Option<&[S]>,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(&orphan_active_candidates_sql(only.is_some()))?;
    let id = |row: &Row<'_>| row.get::<_, String>(0);
    let rows = match only {
        Some(ids) => stmt.query_map(params![cutoff, id_array(ids)], id)?,
        None => stmt.query_map(params![cutoff], id)?,
    };
    collect_rows(rows)
}

/// Production SQL for [`orphan_active_sql_candidates`]: `?1` is the cutoff
/// and, when `scoped`, `?2` the JSON array of item ids. Exposed so the
/// query-plan test can `EXPLAIN` it.
pub(crate) fn orphan_active_candidates_sql(scoped: bool) -> String {
    // The recovery-escalation exclusion: once the transient-recovery
    // sweep has raised an open attention item because a worker's API
    // error is non-retryable (permanent/unrecognised) or the retry
    // cap was reached, this work item must NOT be blindly
    // re-dispatched — it is flagged for a human. Resolving the
    // attention item makes it a candidate again.
    // Live and pre-run occupying statuses are excluded. `queued` is a
    // capacity hold waiting for admission, not an orphan. `running` and
    // `waiting_human` are the same fact — a worker the engine dispatched
    // and has not concluded — differing only in whether its agent is
    // currently blocked on a person; a worker in either one may have
    // released its worker-pool slot without being dead. Excluding them
    // prevents the sweep from reading an unclaimed slot as "dead worker"
    // and abandoning a valid in-flight execution.
    //
    // Deciding that a live row is actually dead is NOT this sweep's
    // job and never was: `dead_pane_sweep`, `husk_pane_sweep`,
    // `lost_workspace_sweep`, `dead_pid_sweep` and `spawn_ack_sweep`
    // each own one death signal, with their own corroboration rules,
    // and reconcile such a row to `orphaned`/`abandoned`. This query
    // legitimately picks the work item up on the pass after that.
    let review_recovery = review_recovery_holds_sql("t.id");
    let upkeep = crate::parking::upkeep_eligible_task_sql("t");
    let held_for_ci = crate::ci_continuation::held_sql("t.id");
    // A named set is an `IN` over the ids so the walk seeks each row by
    // primary key. Folded into one statement with `?2 IS NULL OR ...` it
    // left SQLite no usable term and the walk scanned every task.
    // The unary `+` keeps a named set seeking by id: the status index would
    // otherwise be preferred and read every active item to find the few named.
    let (status, scope) = if scoped {
        ("+t.status", "AND t.id IN (SELECT value FROM json_each(?2))")
    } else {
        ("t.status", "")
    };
    format!(
        "SELECT t.id FROM tasks t
         WHERE {status} = 'active'
           AND t.deleted_at IS NULL
           AND {upkeep}
           AND CAST(t.updated_at AS INTEGER) < ?1
           {scope}
           AND NOT EXISTS (
               SELECT 1 FROM work_executions we
               WHERE we.work_item_id = t.id
                 AND we.status IN ('queued', 'ready', 'claimed', 'running', 'waiting_human')
           )
           AND NOT EXISTS (
               SELECT 1 FROM work_attention_items a
               WHERE a.work_item_id = t.id
                 AND a.status = 'open'
                 AND a.kind IN ('{permanent}', '{exhausted}')
           )
           AND NOT ({review_recovery})
           AND NOT {held_for_ci}
         ORDER BY t.updated_at ASC, t.id ASC",
        upkeep = upkeep,
        permanent = ATTENTION_KIND_RECOVERY_PERMANENT,
        exhausted = ATTENTION_KIND_RECOVERY_EXHAUSTED,
    )
}

/// The orphan sweep's candidate walk: `active` items older than `cutoff`
/// (epoch seconds) with no run pending or live, minus the holds the sweep
/// leaves alone. `only` restricts the walk to the named items. See
/// [`WorkDb::list_orphan_active_candidates`] for each exclusion.
pub(crate) fn orphan_active_candidates<S: AsRef<str>>(
    conn: &Connection,
    cutoff: i64,
    only: Option<&[S]>,
) -> Result<Vec<String>> {
    let candidates = orphan_active_sql_candidates(conn, cutoff, only)?;
    // A completed producer waiting for review admission is not
    // an orphan. Review recovery owns it, even without a batch.
    let held = review_handling_holds(conn, &candidates)?;
    Ok(candidates.into_iter().filter(|id| !held.contains(id)).collect())
}

#[cfg(test)]
mod event_bus_tests {
    use boss_event_bus::TopicFilter;

    use super::*;
    use crate::CreateChoreInput;
    use crate::test_support::{create_ready_chore_execution, create_test_product, open_db};

    #[tokio::test]
    async fn mark_execution_redundant_publishes_execution_terminal() {
        // The terminal event is published only after the transaction commits.
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("test chore")
                    .build(),
            )
            .unwrap();
        let execution = create_ready_chore_execution(&db, chore.id);
        let mut sub = db
            .event_bus()
            .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));

        db.mark_execution_redundant(&execution.id).unwrap();

        let event = sub
            .recv()
            .await
            .expect("ExecutionTerminal published after mark_execution_redundant");
        assert_eq!(
            event,
            Event::ExecutionTerminal {
                execution_id: execution.id.clone(),
                task_id: execution.work_item_id.clone(),
                host_id: "local".to_owned(),
                pool_claim: None,
            }
        );
    }

    #[tokio::test]
    async fn mark_execution_redundant_does_not_republish_on_already_terminal() {
        // A second `mark_execution_redundant` call on an already-`abandoned`
        // execution must be a no-op: no re-write of the row, no second
        // `ExecutionTerminal` publish.
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("test chore")
                    .build(),
            )
            .unwrap();
        let execution = create_ready_chore_execution(&db, chore.id);

        db.mark_execution_redundant(&execution.id).unwrap();

        let mut sub = db
            .event_bus()
            .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));

        db.mark_execution_redundant(&execution.id).unwrap();

        tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
            .await
            .expect_err("no second ExecutionTerminal should be published for an already-terminal execution");
    }
}
