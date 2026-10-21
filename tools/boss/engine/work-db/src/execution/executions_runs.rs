use crate::*;

/// Options for [`WorkDb::cancel_execution_with`].
///
/// Defaults match the historical `cancel_execution` contract: any
/// non-terminal row may be cancelled, with reason `"explicit cancel"`.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CancelExecutionOpts {
    /// Caller-supplied reason written into the
    /// terminalization log line (and, at the RPC layer, the engine
    /// audit trail). Empty/whitespace is treated as unset.
    pub reason: Option<String>,
    /// When true, refuse any execution that is not never-started
    /// (`queued` / `ready` / `waiting_dependency` / `claimed` — see
    /// [`ExecutionStatus::is_pre_run`]). A `claimed` row is still accepted
    /// here: it is in the spawn window but no run has started, and the
    /// requested-host pre-start cancel depends on being able to
    /// terminalize it. Live workers must be stopped via
    /// `bossctl agents stop` instead.
    #[builder(default)]
    pub queued_only: bool,
    /// When true, a never-started cancel with a supplied reason writes that
    /// reason onto `work_executions.last_error`. Opt-in so benign cancels
    /// (parent PR merged, pause-only refusal, `bossctl executions cancel`)
    /// do not stamp a pre-start failure onto a field that `boss task show`
    /// and review-guide reconcile treat as one. Set by requested-host
    /// pre-start failure and host-ineligible cancels.
    #[builder(default)]
    pub record_failure_reason: bool,
    /// When true, the cancel leaves the work item exactly as it was. The
    /// default (`false`) applies the cancel-means-stop contract: when the
    /// cancelled execution is the row's latest and no other non-terminal
    /// execution exists, the row is parked in Backlog (`status = todo`,
    /// `autostart = 0`) with
    /// [`crate::EXECUTION_CANCELLED_DISPATCH_FAILED_REASON`] stamped
    /// so the board shows *why* nothing is queued instead of a phantom
    /// "Queued" card. Opt out only when the caller is about to replace the
    /// execution itself (the merge poller converting a revision, a forced
    /// dispatch cleaning up a row it created) — leaving `autostart = 1`
    /// behind a terminal execution with no successor is the stranded state
    /// `reconcile_work_item_execution` otherwise has to converge later.
    #[builder(default)]
    pub keep_work_item_schedulable: bool,
    /// Who decided the cancel. Written into the park text ("was cancelled
    /// by a human (…)") and the terminalization log line; the app-level
    /// caller also puts it on the execution's dispatch timeline. Defaults to
    /// [`StatusActor::Engine`]: every entry point that does not name an
    /// actor is reached from engine code, and an RPC handler names the
    /// caller it resolved from the peer pid.
    #[builder(default = StatusActor::Engine)]
    pub actor: StatusActor,
    /// Pid of the process that issued the cancel, when it arrived over RPC.
    /// Carried onto the audit record so a cancel traces to its issuer.
    pub peer_pid: Option<i32>,
    /// True when the caller puts this cancel on the execution's dispatch
    /// timeline itself (it holds the async sink and richer context). The
    /// default (`false`) makes the committed cancel publish an
    /// [`Event::ExecutionCancelled`] that the engine's subscriber writes to
    /// the timeline, so a cancel from a path with no sink of its own still
    /// shows up in `bossctl dispatch diagnose`.
    #[builder(default)]
    pub caller_records_timeline: bool,
}

/// Outcome of [`WorkDb::requeue_provider_limit`]. Distinguishes a
/// successor row from a batch member that was orphaned for role-scoped
/// recovery, so callers can tear the worker down in both live cases.
#[derive(Debug, Clone)]
pub enum ProviderLimitRequeue {
    /// A ready successor (new or already linked) will retry the work.
    Requeued(Box<WorkExecution>),
    /// This still-live execution was orphaned so review-batch recovery
    /// can retry the same role. No successor is inserted here.
    OrphanedForRoleRecovery,
    /// The row was already settled; the transaction did not persist.
    AlreadySettled,
}

struct ProviderLimitResume<'a> {
    driver: &'a str,
    signal: &'a boss_engine_driver::ProviderLimitSignal,
    now: i64,
    observe_kiro_concurrency: bool,
}

impl ProviderLimitRequeue {
    /// The successor when this requeue created or adopted one.
    pub fn successor(self) -> Option<WorkExecution> {
        match self {
            Self::Requeued(execution) => Some(*execution),
            Self::OrphanedForRoleRecovery | Self::AlreadySettled => None,
        }
    }
}

impl Default for CancelExecutionOpts {
    fn default() -> Self {
        Self {
            reason: None,
            queued_only: false,
            record_failure_reason: false,
            keep_work_item_schedulable: false,
            actor: StatusActor::Engine,
            peer_pid: None,
            caller_records_timeline: false,
        }
    }
}

/// Prose form of a cancel's actor for the park text ("was cancelled by …").
/// `None` is a cancel that predates provenance, rendered as "not recorded"
/// rather than guessed. Uses the `tasks.last_status_actor` vocabulary
/// ([`StatusActor`]) so dispatch events and the status column read the same.
pub fn describe_cancel_actor(actor: Option<StatusActor>) -> &'static str {
    match actor {
        Some(StatusActor::Human) => "a human",
        Some(StatusActor::Boss) => "the coordinator",
        Some(StatusActor::Engine) => "the engine",
        Some(StatusActor::Boothby) => "Boothby",
        Some(StatusActor::Progression) => "the progression engine",
        None => "a party the engine did not record",
    }
}

/// What [`WorkDb::cancel_execution_with_outcome`] did.
#[derive(Debug, Clone)]
pub struct CancelledExecution {
    /// The execution row after the cancel (`status = cancelled`).
    pub execution: WorkExecution,
    /// Whether the owning work item was parked on the halt surface
    /// (`park_work_item_after_cancel`): `false` when the caller opted out
    /// with `keep_work_item_schedulable`, when the row was not `todo`, or
    /// when this execution was not the row's governing one.
    pub work_item_parked: bool,
}

/// Column list `map_execution` reads, qualified with the `we` alias.
pub(crate) const EXECUTION_COLUMNS: &str = "we.id, we.work_item_id, we.kind, we.status, we.repo_remote_url, we.cube_repo_id, we.cube_lease_id, we.cube_workspace_id, we.workspace_path, we.priority, we.preferred_workspace_id, we.created_at, we.started_at, we.finished_at, we.pre_start_failure_count, we.dispatch_not_before, we.pr_url, we.pr_head_before, we.prefer_is_soft, we.worker_branch_prefix, we.transient_failure_count, we.allow_dirty, we.branch_naming, we.dispatch_wait_reason, we.dispatch_wait_since, we.driver_runtime_state, we.driver, we.model, we.effort_level, we.pr_head_after, we.last_error, we.superseded_by_pr, we.host_id, we.dispatch_wait_blocker_id, we.created_via, we.launch_failed, we.force_launched, we.operator_forced_admission, we.progression_disposition";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mark an execution `cancelled` and stamp `finished_at`. Errors
    /// when the execution is unknown or already in a terminal status
    /// — callers shouldn't try to cancel a row that's already done.
    ///
    /// **Kanban demote policy** (aligned with
    /// [`Self::cancel_running_execution_and_demote_task`]):
    ///
    /// - Cancelling a **live** execution (`running` / `waiting_human`)
    ///   demotes an `active` work item back to `todo` **only when this
    ///   execution is still the work item's latest**, and stamps
    ///   `last_status_actor = 'engine'`. That is the explicit
    ///   stop/abandon path: tear down the current worker and return the
    ///   card to Backlog so the orphan-active sweep does not redispatch
    ///   a ghost-active row.
    /// - Cancelling a **never-started** row (`ready` / `queued` /
    ///   `waiting_dependency`) does **not** touch task status. A human
    ///   (or another execution) may have the card in Doing; yanks from
    ///   cancel of a stale never-started row are the observed bug.
    /// - `in_review`, `done`, and `archived` are always preserved:
    ///   `in_review` means a PR exists and cancel doesn't retract that
    ///   PR, and `done`/`archived` are explicit human transitions that
    ///   the auto-dispatch path is forbidden from downgrading.
    ///
    /// Workspace lease columns are intentionally left intact so the
    /// caller can hand the execution id to
    /// `WorkerCompletionHandler::force_release`, which transfers
    /// lease ownership atomically by clearing the columns itself
    /// before talking to the cube CLI. Trying to clear them inside
    /// this transaction would race the same release path.
    ///
    /// Equivalent to [`Self::cancel_execution_with`] with
    /// [`CancelExecutionOpts::default`].
    pub fn cancel_execution(&self, execution_id: &str) -> Result<WorkExecution> {
        self.cancel_execution_with(execution_id, CancelExecutionOpts::default())
    }

    /// Like [`Self::cancel_execution`], but accepts a reason and the
    /// `queued_only` gate used by `bossctl executions cancel`.
    pub fn cancel_execution_with(&self, execution_id: &str, opts: CancelExecutionOpts) -> Result<WorkExecution> {
        self.cancel_execution_with_outcome(execution_id, opts).map(|outcome| outcome.execution)
    }

    /// Like [`Self::cancel_execution_with`], and stamps cancellation source,
    /// actor, and reason on the same `UPDATE` that moves the row. Existing
    /// callers of [`Self::cancel_execution`] keep writing unattributed rows
    /// until they migrate.
    pub fn cancel_execution_with_provenance(
        &self,
        execution_id: &str,
        opts: CancelExecutionOpts,
        provenance: boss_protocol::CancelProvenance,
        context: DecisionAuditContext,
    ) -> Result<WorkExecution> {
        self.cancel_execution_impl(execution_id, opts, Some(&provenance), &context).map(|outcome| outcome.execution)
    }

    pub fn cancel_execution_with_outcome(&self, execution_id: &str, opts: CancelExecutionOpts) -> Result<CancelledExecution> {
        self.cancel_execution_impl(execution_id, opts, None, &DecisionAuditContext::default())
    }

    fn cancel_execution_impl(
        &self,
        execution_id: &str,
        opts: CancelExecutionOpts,
        provenance: Option<&boss_protocol::CancelProvenance>,
        context: &DecisionAuditContext,
    ) -> Result<CancelledExecution> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let reason = provenance
            .map(|p| p.reason.clone())
            .or_else(|| normalize_optional_text(opts.reason.clone()))
            .unwrap_or_else(|| "explicit cancel".to_owned());
        let mut pending = PendingEvents::new();
        let (updated, work_item_parked) =
            cancel_execution_in_tx_with_provenance(&tx, &mut pending, execution_id, opts, provenance, context)?;
        self.commit_pending(tx, pending)?;
        // `connect()` is a process-wide mutex; drop it before the review-guide
        // follow-up, which needs its own connection.
        drop(conn);
        if existing.kind == ExecutionKind::PrReviewGuide
            && let Err(err) = self.finish_pr_review_guide_attempt_for_terminal_execution(
                execution_id,
                ExecutionStatus::Cancelled,
                &reason,
                false,
            )
        {
            tracing::warn!(
                execution_id = %execution_id,
                ?err,
                "review-guide: cancelled the execution but failed to cancel the bound attempt",
            );
        }
        Ok(CancelledExecution {
            execution: updated,
            work_item_parked,
        })
    }

    /// Transition a non-terminal execution to the `orphaned` terminal
    /// status. Used by the startup reaper and the manual `bossctl
    /// agents reap` path when a worker process has died (or is
    /// presumed dead) but the engine has no other clean signal that
    /// it should stop treating the row as live.
    ///
    /// The workspace lease columns (`cube_lease_id`,
    /// `cube_workspace_id`, `workspace_path`) are intentionally left
    /// intact. Resume reads preserved work from the `preserved/<execution>`
    /// bookmark, not this working copy; `boss_engine::workspace_lease_release`
    /// releases the lease once the pane is gone and no process still has its
    /// cwd inside the workspace. Preservation is best effort and a failure
    /// is reported through `preserved_work_needs_inspection`. If those gates fail the
    /// columns stay so a later pass can retry; cube's TTL is the backstop.
    ///
    /// Any non-terminal `work_runs` rows attached to the execution are
    /// stamped `orphaned` with the same reason recorded as
    /// `result_summary`, so the run history reflects how the row went
    /// terminal rather than leaving it `active` forever.
    ///
    /// Errors when the execution is unknown or already terminal —
    /// callers shouldn't try to reap a row that's already done.
    pub fn mark_execution_orphaned(&self, execution_id: &str, reason: &str) -> Result<WorkExecution> {
        self.mark_execution_orphaned_inner(execution_id, reason, None)
    }

    /// Transition a non-terminal execution to `orphaned` and atomically record
    /// its unique `stale_reap` guardrail event in the same transaction.
    ///
    /// Fails without inserting a guardrail event when the execution is unknown
    /// or already terminal, so repeated sweeps or races count at most once per
    /// execution.
    pub fn mark_execution_orphaned_with_stale_reap(
        &self,
        execution_id: &str,
        reason: &str,
        stale_reap: StaleReapGuardrailInput,
    ) -> Result<WorkExecution> {
        self.mark_execution_orphaned_inner(execution_id, reason, Some(stale_reap))
    }

    fn mark_execution_orphaned_inner(
        &self,
        execution_id: &str,
        reason: &str,
        stale_reap: Option<StaleReapGuardrailInput>,
    ) -> Result<WorkExecution> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if existing.status.is_terminal() {
            bail!(
                "execution {execution_id} is already in terminal status `{}` and cannot be reaped as orphaned",
                existing.status
            );
        }
        let now = now_string();
        tx.execute(
            "UPDATE work_executions
             SET status = 'orphaned',
                 finished_at = COALESCE(finished_at, ?2), last_error = ?3
             WHERE id = ?1",
            params![execution_id, now.as_str(), reason],
        )?;
        // Stamp any still-active work_runs as orphaned so the run
        // history matches the execution status. result_summary holds
        // the reaper's reason so an operator inspecting the row can
        // see why the engine terminated it.
        tx.execute(
            "UPDATE work_runs
             SET status = 'orphaned',
                 result_summary = COALESCE(result_summary, ?3),
                 finished_at = COALESCE(finished_at, ?2)
             WHERE execution_id = ?1
               AND finished_at IS NULL",
            params![execution_id, now.as_str(), reason],
        )?;
        // Reason durability for a run row that was already closed at
        // spawn-return — e.g. `PaneSpawnRunner` stamps `work_runs.finished_at`
        // (with a generic "spawned pane" `result_summary`) the instant the
        // pane comes up, before the worker ever produces a shell. Both guards
        // on the write above (`finished_at IS NULL`, `COALESCE(result_summary,
        // …)`) are then already defeated by the time a never-started-spawn
        // reap runs, so the real orphan reason never reaches the database —
        // only a rotating log has it. `error_text` is otherwise untouched by
        // that spawn-confirm write, so stamp it on the execution's most
        // recent run row regardless of `finished_at`, without overwriting a
        // legitimate existing value (ordering-by-recency instead of widening
        // the write above to be unconditional).
        tx.execute(
            "UPDATE work_runs
             SET error_text = COALESCE(NULLIF(error_text, ''), ?2)
             WHERE id = (
                 SELECT id FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1
             )",
            params![execution_id, reason],
        )?;
        let updated = query_execution(&tx, execution_id)?
            .with_context(|| format!("unknown execution after orphan reap: {execution_id}"))?;
        // Canonical terminalization trace. `mark_execution_orphaned` is the
        // stale-reap / dead-pane / lost-workspace terminal-transition site;
        // its many callers log inconsistently (some not at all), so a run
        // that went terminal "with no trace line stating the actual cause"
        // was the exact instrumentation gap behind the ack-timeout /
        // stale-reap contradiction (a live worker whose execution the engine
        // had already terminalized). Emit one greppable line naming the
        // prior status and reason at the moment of the transition, so the
        // next occurrence is attributable from the trace alone.
        tracing::warn!(
            execution_id = %execution_id,
            work_item_id = %updated.work_item_id,
            from_status = %existing.status,
            to_status = %updated.status,
            reason = %reason,
            "execution terminalized: orphan reap",
        );
        crate::finding_confirmation::raise_engine_decision_in_tx(
            &tx,
            execution_id,
            "engine:finding_confirmation",
            None,
        )?;
        let mut pending = PendingEvents::new();
        stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
        if let Some(reap) = stale_reap.as_ref() {
            crate::execution_guardrails::insert_stale_reap_event_in_tx(&tx, execution_id, reap)?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        drop(conn);
        if existing.kind == ExecutionKind::PrReviewGuide
            && let Err(err) = self.finish_pr_review_guide_attempt_for_terminal_execution(
                execution_id,
                ExecutionStatus::Orphaned,
                reason,
                false,
            )
        {
            tracing::warn!(
                execution_id = %execution_id,
                ?err,
                "review-guide: orphaned the execution but failed to fail the bound attempt",
            );
        }
        Ok(updated)
    }

    /// Reverse an *inferred* terminalization: put an execution the engine
    /// wrongly declared dead back into the live state its still-running worker
    /// actually occupies.
    ///
    /// ## Why a terminal status is ever reversed
    ///
    /// `orphaned` and `abandoned` are not decisions — they are **guesses**.
    /// Every site that writes them ([`Self::mark_execution_orphaned`],
    /// `boss_engine::spawn_ack_sweep`, `boss_engine::dead_pid_sweep`, the orphan
    /// sweep's `request_execution_with_live_check`) is inferring "the worker
    /// must be gone" from the absence of a signal: no ack, no pid, no pool
    /// claim, no hook. Absence of a signal is exactly what a degraded network
    /// or a slow post-sleep RPC drain produces for a worker that is perfectly
    /// alive. When that worker subsequently proves itself — a hook arrives, or
    /// its recorded pid answers a probe — the guess is *disproven*, and the
    /// only correct response is to withdraw it.
    ///
    /// Leaving it standing is what produced the 2026-07-28 duplicate-dispatch
    /// storm: the row stayed terminal, so its work item stayed eligible for
    /// re-dispatch, so a second (then third) worker was spawned on top of a
    /// live one.
    ///
    /// `cancelled`, `completed` and `failed` are NOT reversible here and the
    /// call errors on them. Those are real decisions — an operator stopped the
    /// run, or the worker finished, or it genuinely errored — and a surviving
    /// process contradicting one of them means the process should be reaped,
    /// not the record rewritten.
    ///
    /// ## What it restores
    ///
    /// - The execution goes back to the status a healthy pane-hosted worker
    ///   occupies: `running` for a `pr_review` reviewer pane, `waiting_human`
    ///   for every other kind — the same split
    ///   `runner::pane_spawn` applies at spawn time, kept in one rule so the
    ///   re-adopted row is indistinguishable from a never-lost one.
    ///   `waiting_human` additionally makes the row invisible to
    ///   [`Self::list_orphan_active_candidates`], which is what stops the
    ///   re-dispatch storm at its source.
    /// - `finished_at` is cleared on the *execution*: the execution did not
    ///   finish. The latest run row's `finished_at` is left alone unless that
    ///   row itself was stamped `orphaned` by the reap (see below) — a
    ///   spawn-ack-timeout leaves the run `completed`, and that status is
    ///   the run's own history, not an inference to withdraw.
    /// - The latest run's `liveness_anchor_at` is refreshed to the readoption
    ///   moment, resetting the pane-attach age used by durable liveness
    ///   reconcilers — [`Self::latest_run_started_epoch_for_execution`]
    ///   anchors on `COALESCE(liveness_anchor_at, started_at, created_at)`
    ///   precisely so this write is what it reads. Without the reset, a
    ///   false reap followed by readoption immediately re-enters the same
    ///   overdue state and oscillates on every sweep. `started_at` is
    ///   immutable: it is the moment the pane-spawn ran, and is also read by
    ///   [`crate::cost_report_db`] and
    ///   [`crate::attention_reconcile::work_resumed_evidence`].
    ///   Stomping it made `bossctl agents status` print spawn-finished
    ///   before spawn-started. `created_at` remains untouched too.
    /// - A positively observed `shell_pid`, when supplied, is stored on that
    ///   same latest run in the transaction. Non-positive values are rejected;
    ///   readoption never persists the historical `0` sentinel as liveness.
    /// - The latest `work_runs` row is un-orphaned **only if the reap was what
    ///   stamped it**. A row this execution finished legitimately is
    ///   `completed`/`failed` and its `status`/`finished_at`/`result_summary`
    ///   are left exactly as they are — only `liveness_anchor_at`/`shell_pid`
    ///   (the liveness-facing fields above) are refreshed regardless of status.
    /// - A work item demoted to `todo` by the reap is put back to `active`,
    ///   but only when this execution is still its latest — the same
    ///   latest-execution guard [`demote_active_if_latest_execution`] applies
    ///   in the other direction, so a newer execution driving the row is never
    ///   clobbered.
    ///
    /// ## Refusals
    ///
    /// Errors when the execution is unknown, when its status is not
    /// `orphaned` (the only inferred terminal), or when the work item already
    /// has a DIFFERENT live execution. `abandoned` is a deliberate idle-park
    /// decision and is refused here even if a caller asks. The last check is
    /// the anti-duplication invariant restated at the storage layer:
    /// re-adopting into a row that already has a live worker would create
    /// precisely the double-worker state this whole change exists to prevent.
    pub fn readopt_inferred_terminal_execution(
        &self,
        execution_id: &str,
        evidence: &str,
        observed_shell_pid: Option<i64>,
    ) -> Result<(WorkExecution, bool)> {
        if observed_shell_pid.is_some_and(|pid| pid <= 0) {
            bail!("refusing to re-adopt {execution_id} with a non-positive observed shell pid");
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if !matches!(existing.status, ExecutionStatus::Orphaned) {
            bail!(
                "execution {execution_id} is `{}`, which is a deliberate outcome rather than an \
                 inferred death; only `orphaned` may be re-adopted",
                existing.status
            );
        }
        let conflicting: Option<String> = tx
            .query_row(
                "SELECT id FROM work_executions
                 WHERE work_item_id = ?1
                   AND id != ?2
                   AND status IN ('running', 'waiting_human')
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                params![existing.work_item_id, execution_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(conflicting) = conflicting {
            bail!(
                "refusing to re-adopt {execution_id}: work item {} already has a live execution \
                 ({conflicting}); re-adopting would put two workers on one row",
                existing.work_item_id
            );
        }

        // The status a healthy pane-hosted worker sits in: its pane is up
        // and its agent is working, whatever the execution kind. A
        // re-adopted worker is by definition one whose hooks proved it
        // alive, so restoring it to `waiting_human` would assert the one
        // thing the evidence contradicts.
        let restored = ExecutionStatus::Running;
        let now = now_string();
        tx.execute(
            "UPDATE work_executions
             SET status = ?2,
                 finished_at = NULL
             WHERE id = ?1",
            params![execution_id, restored.as_str()],
        )?;
        // Reset the liveness-facing fields on the latest run row
        // unconditionally — deliberately not gated on that row's own
        // `status`. See the doc comment above for why: the ack-timeout case
        // this exists to fix leaves the run row `completed`, not `orphaned`.
        let liveness_age_reset = tx.execute(
            "UPDATE work_runs
             SET liveness_anchor_at = ?2,
                 shell_pid = COALESCE(?3, shell_pid)
             WHERE id = (
                 SELECT id FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1
             )",
            params![execution_id, now.as_str(), observed_shell_pid],
        )? > 0;
        // Un-orphan the latest run row, but only when the reap is what
        // stamped it. A run that ended on its own terms is `completed` /
        // `failed` and its status/finished_at/result_summary stay exactly as
        // they are — only the liveness-facing write above touches such a row.
        tx.execute(
            "UPDATE work_runs
             SET status = 'active',
                 finished_at = NULL,
                 result_summary = NULL
             WHERE id = (
                 SELECT id FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1
             ) AND status = 'orphaned'",
            params![execution_id],
        )?;
        // Reverse a demote, under the same latest-execution guard the demote
        // itself uses.
        crate::task_status_audit::execute(
            &tx,
            "readopt_inferred_terminal_execution",
            "engine",
            "UPDATE tasks
             SET status            = 'active',
                 last_status_actor = 'engine',
                 updated_at        = ?2
             WHERE id             = ?1
               AND status         = 'todo'
               AND deleted_at     IS NULL
               AND ?3 = (
                   SELECT id FROM work_executions
                   WHERE work_item_id = ?1
                   ORDER BY created_at DESC, id DESC
                   LIMIT 1
               )",
            params![existing.work_item_id, now.as_str(), execution_id],
        )?;
        // The orphan reap closed this execution's review-guide attempt on
        // the strength of the same inferred death this write reverses. Bring
        // the attempt back with the execution, or the live worker has no
        // running attempt to submit its guide to.
        let reopened_review_guide_attempt = if existing.kind == ExecutionKind::PrReviewGuide {
            crate::review_guide_jobs::reopen_review_guide_attempt_for_readoption(&tx, execution_id, &now, false)?
        } else {
            None
        };

        let updated = query_execution(&tx, execution_id)?
            .with_context(|| format!("unknown execution after re-adoption: {execution_id}"))?;
        // Counterpart to the canonical "execution terminalized" trace that
        // every terminal-transition site emits. A re-adoption is the only
        // transition that runs the other way, so it gets one greppable line
        // naming the status it reversed and the evidence that disproved it —
        // otherwise a row would appear to have left a terminal state with no
        // recorded cause, which is the same instrumentation gap that made the
        // ack-timeout / stale-reap contradiction so hard to attribute.
        tracing::warn!(
            execution_id = %execution_id,
            work_item_id = %updated.work_item_id,
            from_status = %existing.status,
            to_status = %updated.status,
            evidence = %evidence,
            reopened_review_guide_attempt = ?reopened_review_guide_attempt,
            "execution re-adopted: inferred death disproven by a live worker",
        );
        // No bus event: `Event` carries only terminal-direction lifecycle
        // signals, and publishing `ExecutionTerminal` for a row that just LEFT
        // terminal would tell every subscriber the opposite of what happened.
        // The UI refresh is the caller's job via `publish_work_item_changed`,
        // the same layer that handles it for `force_stop_execution_as`.
        commit_and_publish(tx, PendingEvents::new(), &self.event_bus)?;
        Ok((updated, liveness_age_reset))
    }

    /// Auto-resume a work item whose worker stalled or died on a
    /// *transient* Claude API error. In one transaction:
    ///
    ///   1. If `dead_execution_id` is still non-terminal, mark it
    ///      `orphaned` (and stamp any still-active runs `orphaned` with
    ///      `reason`). Orphaned — not abandoned — so the successor's
    ///      dispatch can find it as its recovery predecessor
    ///      ([`Self::recovery_predecessor`]) and restore the unpublished work
    ///      preserved when its workspace lease is released.
    ///   2. Reuse the live successor if one exists, else insert a fresh
    ///      `ready` execution for the same work item, carrying
    ///      `transient_failure_count = new_count` and deferred until
    ///      `dispatch_not_before_epoch` (the backoff window — the same
    ///      `dispatch_not_before` gate the pre-start retry path uses,
    ///      honoured by [`Self::list_ready_executions`]).
    ///
    /// The successor states no workspace preference. Dispatch leases any free
    /// workspace, never the predecessor's, and brings the predecessor's work
    /// across through the preserved tip recorded when its lease is released;
    /// so the row carries no `preferred_workspace_id` and no `allow_dirty`,
    /// which nothing on that path would read. What it does depend on is that
    /// the predecessor's work is preserved and its lease released. The caller
    /// confirms worker teardown and attempts that release first; if the lease
    /// is kept, this method still runs, and dispatch holds the successor
    /// ([`Self::recovery_predecessor_holding_lease`]) until the now-terminal
    /// predecessor's lease is released by the leftover-lease sweep, so the
    /// successor never starts from trunk.
    ///
    /// If another reconciler already created the live successor (the next
    /// execution of the work item and kind, non-terminal, of a kind that
    /// recovers from its predecessor), that row is reused instead of inserting
    /// a duplicate, with its `transient_failure_count` and `dispatch_not_before`
    /// raised to at least the requested values. Otherwise a fresh `ready`
    /// execution is inserted.
    ///
    /// Returns the successor, new or reused. Because the work item now has a
    /// live execution, the orphan-active sweep skips it (no double dispatch).
    ///
    /// Returns `None`, changing nothing, when the predecessor was settled by
    /// someone else while the caller was preserving its work: it is already
    /// `cancelled`, `completed`, `failed` or `abandoned`. A resume there would
    /// restart cancelled work or duplicate finished work. Only an `orphaned`
    /// predecessor (another recovery path got there first) still resumes.
    /// For a batch-owned review, orphans the stopped predecessor and returns
    /// `None` without a successor: role-scoped review recovery owns its retry.
    pub fn request_resume_execution(
        &self,
        dead_execution_id: &str,
        new_count: i64,
        dispatch_not_before_epoch: i64,
        reason: &str,
    ) -> Result<Option<WorkExecution>> {
        Ok(self
            .resume_execution_with_limit(dead_execution_id, new_count, dispatch_not_before_epoch, reason, None)?
            .successor())
    }

    /// Requeue a provider-limited attempt without charging either retry budget.
    pub fn requeue_provider_limit(
        &self,
        execution_id: &str,
        driver: &str,
        signal: &boss_engine_driver::ProviderLimitSignal,
        now: i64,
        reason: &str,
    ) -> Result<ProviderLimitRequeue> {
        self.requeue_provider_limit_inner(execution_id, driver, signal, now, reason, true)
    }

    /// Same as [`Self::requeue_provider_limit`], but the Kiro cap for this
    /// stall was already applied (live refusal, then a failed in-place resume).
    pub fn requeue_provider_limit_already_observed(
        &self,
        execution_id: &str,
        driver: &str,
        signal: &boss_engine_driver::ProviderLimitSignal,
        now: i64,
        reason: &str,
    ) -> Result<ProviderLimitRequeue> {
        self.requeue_provider_limit_inner(execution_id, driver, signal, now, reason, false)
    }

    fn requeue_provider_limit_inner(
        &self,
        execution_id: &str,
        driver: &str,
        signal: &boss_engine_driver::ProviderLimitSignal,
        now: i64,
        reason: &str,
        observe_kiro_concurrency: bool,
    ) -> Result<ProviderLimitRequeue> {
        self.resume_execution_with_limit(
            execution_id,
            0,
            now,
            reason,
            Some(ProviderLimitResume {
                driver,
                signal,
                now,
                observe_kiro_concurrency,
            }),
        )
    }

    fn resume_execution_with_limit(
        &self,
        dead_execution_id: &str,
        new_count: i64,
        dispatch_not_before_epoch: i64,
        reason: &str,
        provider: Option<ProviderLimitResume<'_>>,
    ) -> Result<ProviderLimitRequeue> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let dead = query_execution(&tx, dead_execution_id).require("execution", dead_execution_id)?;
        let mut new_count = new_count;
        let mut dispatch_not_before_epoch = dispatch_not_before_epoch;
        let mut source = "failure_backoff";
        if let Some(provider) = provider.as_ref() {
            let driver = provider.driver;
            let signal = provider.signal;
            let now = provider.now;
            let existing: Option<String> = tx.query_row(
                "SELECT provider_resume_id FROM work_executions WHERE id=?1",
                [dead_execution_id],
                |row| row.get(0),
            )?;
            if let Some(id) = existing {
                return Ok(match query_execution(&tx, &id)? {
                    Some(execution) => ProviderLimitRequeue::Requeued(Box::new(execution)),
                    None => ProviderLimitRequeue::AlreadySettled,
                });
            }
            new_count = dead.transient_failure_count;
            if signal.worker_error_class(now) == boss_engine_driver::WorkerErrorClass::QuotaExhausted {
                crate::driver_exhaustion::record_exhaustion(&tx, driver, dead_execution_id, signal, now)?;
                source = boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_DRIVER_QUOTA;
            } else {
                crate::driver_exhaustion::clear_own_probe(&tx, driver, dead_execution_id)?;
                dispatch_not_before_epoch =
                    now.saturating_add(i64::try_from(signal.wait_secs(now).unwrap_or(60)).unwrap_or(60));
                source = boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT;
            }
            if crate::kiro_concurrency::signals_kiro_concurrency_cap(driver, signal) {
                // Per-attempt retry hold. Allocation still admits other Kiro
                // work up to the cap; this source is not cleared when that
                // allocation succeeds.
                dispatch_not_before_epoch = crate::kiro_concurrency::successor_not_before(signal, now);
                source = boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT;
                if provider.observe_kiro_concurrency {
                    crate::kiro_concurrency::observe_in(&tx, dead_execution_id, &signal.provider_message, now)?;
                }
            }
            tx.execute(
                "UPDATE work_executions SET terminal_cause='provider_limit', last_error=?2 WHERE id=?1",
                params![dead_execution_id, reason],
            )?;
        }

        if provider.is_some() {
            tx.execute("UPDATE work_runs SET error_text=?2 WHERE id=(SELECT id FROM work_runs WHERE execution_id=?1 ORDER BY created_at DESC, id DESC LIMIT 1)",
                params![dead_execution_id, reason])?;
        }

        if dead.status.is_terminal() && dead.status != ExecutionStatus::Orphaned {
            return Ok(ProviderLimitRequeue::AlreadySettled);
        }

        let now = now_string();
        if !dead.status.is_terminal() {
            tx.execute(
                "UPDATE work_executions
                 SET status = 'orphaned',
                     finished_at = COALESCE(finished_at, ?2),
                     last_error = ?3
                 WHERE id = ?1",
                params![dead_execution_id, now.as_str(), reason],
            )?;
            tx.execute(
                "UPDATE work_runs
                 SET status = 'orphaned',
                     result_summary = COALESCE(result_summary, ?3),
                     finished_at = COALESCE(finished_at, ?2)
                 WHERE execution_id = ?1
                   AND finished_at IS NULL",
                params![dead_execution_id, now.as_str(), reason],
            )?;
            // Persist the reason on the latest run even when it was already
            // closed; see `mark_execution_orphaned`.
            tx.execute(
                "UPDATE work_runs
                 SET error_text = COALESCE(NULLIF(TRIM(error_text), ''), ?2)
                 WHERE id = (
                     SELECT id FROM work_runs
                     WHERE execution_id = ?1
                     ORDER BY created_at DESC, id DESC
                     LIMIT 1
                 )",
                params![dead_execution_id, reason],
            )?;
        }

        tx.execute(
            "UPDATE work_executions SET last_error = COALESCE(NULLIF(TRIM(last_error), ''), ?2)
             WHERE id = ?1",
            params![dead_execution_id, reason],
        )?;

        // Batch retries must preserve the role and its bounded attempt
        // policy. The generic resume INSERT has no member row; orphan the
        // stopped predecessor and let review recovery retry it instead.
        if dead.kind == ExecutionKind::PrReview {
            let cycle_root = crate::chain_helpers::chain_root(&tx, &dead.work_item_id)?;
            if crate::review_batches::member_for_execution_in(&tx, dead_execution_id)?.is_some()
                || crate::review_batches::has_live_pre_merge_review_batch_in(&tx, &cycle_root)?
            {
                let mut pending = PendingEvents::new();
                crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(
                    &tx,
                    self.review_pool_size,
                    &mut pending,
                )?;
                commit_and_publish(tx, pending, self.event_bus())?;
                return Ok(if dead.status == ExecutionStatus::Orphaned {
                    ProviderLimitRequeue::AlreadySettled
                } else {
                    ProviderLimitRequeue::OrphanedForRoleRecovery
                });
            }
        }

        // Another reconciler can settle the run while teardown is in flight.
        // Adopt the successor it created, but only the row that is genuinely
        // this execution's resume: the next execution of the work item and
        // kind, still live, and of a kind that recovers from its predecessor.
        // Read-only kinds (PR review batch members share one work item) have
        // no recovery predecessor, so a later row there is a sibling, never a
        // resume. A terminal row is finished work, not a successor.
        if !dead.kind.never_writes_pr_branch() {
            let next: Option<String> = tx
                .query_row(
                    "SELECT id FROM work_executions WHERE work_item_id = ?1 AND kind = ?2
                 AND rowid > (SELECT rowid FROM work_executions WHERE id = ?3)
                 ORDER BY rowid ASC LIMIT 1",
                    params![dead.work_item_id, dead.kind.as_str(), dead_execution_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = next {
                let candidate = query_execution(&tx, &id)?.context("resume successor disappeared")?;
                if !candidate.status.is_terminal() {
                    // The retry budget and backoff still apply to the adopted
                    // row: raise, never lower, what the other reconciler set.
                    tx.execute(
                        "UPDATE work_executions
                         SET transient_failure_count = MAX(transient_failure_count, ?2),
                             dispatch_not_before_source = CASE
                                 WHEN dispatch_not_before IS NULL
                                      OR CAST(dispatch_not_before AS INTEGER) < ?3
                                 THEN ?4 ELSE dispatch_not_before_source END,
                             dispatch_not_before = CASE
                                 WHEN dispatch_not_before IS NULL
                                      OR CAST(dispatch_not_before AS INTEGER) < ?3
                                 THEN ?3 ELSE dispatch_not_before END
                         WHERE id = ?1",
                        params![id, new_count, dispatch_not_before_epoch.to_string(), source],
                    )?;
                    if let Some(provider) = provider.as_ref() {
                        crate::driver_exhaustion::link_provider_resume(
                            &tx,
                            &dead,
                            &id,
                            source,
                            dispatch_not_before_epoch,
                            provider.driver,
                        )?;
                    }
                    let successor = query_execution(&tx, &id)?.context("resume successor disappeared")?;
                    tx.commit()?;
                    return Ok(ProviderLimitRequeue::Requeued(Box::new(successor)));
                }
            }
        }

        let new_id = next_id("exec");
        let dispatch_not_before = dispatch_not_before_epoch.to_string();
        let branch_naming_json = serde_json::to_string(&dead.branch_naming).unwrap_or_default();
        // Copy `owner_task_id` from the predecessor. A `pr_review_guide`
        // successor binds to the same comparison; dropping the column would
        // make its runs task-less even though the predecessor was attributed.
        tx.execute(
            "INSERT INTO work_executions (
                id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                cube_workspace_id, workspace_path, priority,
                created_at, started_at, finished_at, prefer_is_soft,
                transient_failure_count, dispatch_not_before, branch_naming, dispatch_not_before_source,
                owner_task_id
             ) VALUES (?1, ?2, ?3, 'ready', ?4, ?5, NULL, NULL, NULL, ?6, ?7, NULL, NULL, ?8, ?9, ?10, ?11, ?13,
                (SELECT owner_task_id FROM work_executions WHERE id = ?12))",
            params![
                new_id,
                dead.work_item_id,
                dead.kind.as_str(),
                dead.repo_remote_url,
                dead.cube_repo_id,
                dead.priority,
                now,
                dead.prefer_is_soft as i64,
                new_count,
                dispatch_not_before,
                branch_naming_json,
                dead_execution_id,
                source,
            ],
        )?;
        driver_allocation::record_allocated_driver_for_resume(
            &tx,
            &new_id,
            &dead.work_item_id,
            dead.kind.clone(),
            &now,
        )?;
        if let Some(provider) = provider.as_ref() {
            crate::driver_exhaustion::link_provider_resume(
                &tx,
                &dead,
                &new_id,
                source,
                dispatch_not_before_epoch,
                provider.driver,
            )?;
        }

        let new_execution = query_execution(&tx, &new_id)?
            .with_context(|| format!("missing execution after resume insert: {new_id}"))?;
        tx.commit()?;
        Ok(ProviderLimitRequeue::Requeued(Box::new(new_execution)))
    }

    /// Path of the most recent run's transcript for `execution_id`, or
    /// `None` if no run recorded one. Used by the transient-recovery
    /// sweep to read the worker's transcript tail (the ground-truth
    /// signal for whether it stalled on an API error).
    pub fn latest_transcript_path(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT transcript_path FROM work_runs
             WHERE execution_id = ?1 AND transcript_path IS NOT NULL
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
            params![execution_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map(Option::flatten)
        .map_err(Into::into)
    }

    /// Raise a work-item-scoped attention item for `work_item_id` unless
    /// one with the same `kind` is already open. Idempotent so repeated
    /// recovery-sweep passes don't pile up duplicate rows. Returns the
    /// existing or newly-created item's id. Used by the transient-recovery
    /// sweep to escalate non-retryable / retry-exhausted workers.
    ///
    /// Filing runs [`require_registered_attention_kind`]: a signal the engine can
    /// raise but has not declared a way to lower is the defect
    /// `boss_engine::attention_lifecycle` exists to prevent, so an unregistered
    /// kind is rejected with a typed error.
    ///
    /// Deduping onto the open row stamps its `last_raised_at`
    /// ([`reraise_open_work_item_attention`]) so a condition that trips
    /// again while the row is still open is not resolved by evidence from
    /// before the current occurrence.
    pub fn upsert_work_item_attention(
        &self,
        work_item_id: &str,
        kind: &str,
        title: &str,
        body_markdown: &str,
    ) -> Result<String> {
        require_registered_attention_kind(kind)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let _ = product_id_for_work_item(&tx, work_item_id)?;
        let id = match reraise_open_work_item_attention(&tx, work_item_id, kind)? {
            Some(id) => id,
            None => {
                let id = next_id("attn");
                let now = now_string();
                tx.execute(
                    "INSERT INTO work_attention_items (
                        id, execution_id, work_item_id, kind, status, title, body_markdown, created_at,
                        resolved_at, last_raised_at
                     ) VALUES (?1, NULL, ?2, ?3, 'open', ?4, ?5, ?6, NULL, ?6)",
                    params![id, work_item_id, kind, title, body_markdown, now],
                )?;
                id
            }
        };
        tx.commit()?;
        Ok(id)
    }

    /// Resolve every open work-item-scoped `work_attention_items` row of
    /// `kind` (for example, product-level engine-health notices once the
    /// underlying subsystem reports healthy again). Returns the resolved rows
    /// so callers can push live updates when needed.
    pub fn resolve_open_work_item_attention_kind(&self, kind: &str) -> Result<Vec<WorkAttentionItem>> {
        require_registered_attention_kind(kind)?;
        let mut conn = self.connect()?;
        let has_open: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM work_attention_items
                  WHERE work_item_id IS NOT NULL
                    AND kind = ?1
                    AND status = 'open'
             )",
            [kind],
            |row| row.get(0),
        )?;
        if !has_open {
            return Ok(Vec::new());
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM work_attention_items
                  WHERE work_item_id IS NOT NULL
                    AND kind = ?1
                    AND status = 'open'",
            )?;
            collect_rows(stmt.query_map([kind], |row| row.get::<_, String>(0))?)?
        };
        if ids.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }
        resolve_work_attention_kind_in_tx(&tx, None, kind)?;
        let mut resolved = Vec::with_capacity(ids.len());
        for id in &ids {
            if let Some(item) = query_attention_item(&tx, id)? {
                resolved.push(item);
            }
        }
        tx.commit()?;
        Ok(resolved)
    }

    /// Return the run ids that belong to `execution_id` and have not
    /// yet finished. The cancel-execution flow uses this to find any
    /// tmux pane the execution still backs so the engine can
    /// release it in addition to the cube workspace.
    pub fn active_run_ids_for_execution(&self, execution_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id FROM work_runs
             WHERE execution_id = ?1
               AND finished_at IS NULL",
        )?;
        let rows = stmt.query_map([execution_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Build a map from `cube_lease_id` → `execution_id` for every
    /// execution row that currently records a lease. Used by
    /// `WorkspacePoolSummary` to annotate cube's view of the pool with
    /// the engine's own knowledge of which lease is backing which
    /// execution. Rows without a lease (`cube_lease_id IS NULL`) are
    /// skipped.
    pub fn lease_to_execution_map(&self) -> Result<HashMap<String, String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT cube_lease_id, id
             FROM work_executions
             WHERE cube_lease_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        let mut map = HashMap::new();
        for row in rows {
            let (lease_id, execution_id) = row?;
            map.insert(lease_id, execution_id);
        }
        Ok(map)
    }

    /// Ready executions the dispatcher's `drain_ready_queue` picks from, in
    /// dispatch order — the *only* place that order is decided, since all
    /// three worker pools (main / automation / review) share this single
    /// queue and split by per-row pool classification downstream (see
    /// `ExecutionCoordinator::pool_for_execution`).
    ///
    /// Sort key (operator directive: revisions before tasks/chores, ordered
    /// by revision kind — highest priority first):
    ///
    /// ```text
    /// (DispatchClass ASC, work_executions.priority DESC, created_at ASC, id ASC)
    /// ```
    ///
    /// `DispatchClass` (see `dispatch_class.rs`) ranks 1=merge-conflict-fixing
    /// revision, 2=CI-fixing revision, 3=automated-PR-review-finding
    /// revision, 4=any other revision, 5=any other task/chore. The `CASE`
    /// below is the SQL mirror of `DispatchClass::classify` — GLOB (not
    /// LIKE) is used deliberately because `created_via` prefixes like
    /// `pr_review:` contain a literal underscore that LIKE's `_` wildcard
    /// would otherwise treat as "any one character". Within a class, the
    /// existing `priority` column (still respected) then plain FIFO by
    /// `created_at`/`id` break ties, exactly as before this change.
    ///
    /// This orders the queue; it does not decide which pool's capacity a
    /// row may take. `drain_ready_queue` walks the returned order twice so
    /// that automation ranks below all mainline work for an *interactive*
    /// slot regardless of where it lands in this sort — see
    /// `crate::dispatch_spillover` and `DispatchClass`'s docs.
    ///
    /// Ahead of every key above: a row whose work item is at the human-only
    /// `critical` priority (`work/critical_priority.rs`) sorts first,
    /// regardless of dispatch class, execution priority, or age — oldest
    /// critical first among themselves — except `progression` rows, which stay
    /// ordered by stuck age (`created_at`) inside the progression pool. The
    /// drain also exempts those critical rows from the interactive concurrency
    /// cap and an operator pause; see [`Self::list_critical_ready_execution_ids`].
    pub fn list_ready_executions(&self) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        // A progression run is ranked by how long its item has been stuck (the
        // sweep mints oldest-stuck first, and `created_at` then `id` keep that
        // order), not by the class of the item it is bound to: it competes only
        // with other progression runs, for the progression pool's own slots.
        // `dispatch_queue_order_sql` carries that rule, the dispatch classes
        // and the critical-priority exemption. Admission of unminted overflow
        // uses `dispatch_task_queue_order_sql`, which shares the class CASE
        // and ranks TEXT task priority numerically.
        let order = crate::dispatch_class::dispatch_queue_order_sql("we", "t");
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let sql = format!(
            "SELECT {EXECUTION_COLUMNS} \
             FROM work_executions we \
             LEFT JOIN tasks t ON t.id = we.work_item_id \
             WHERE we.status = 'ready' \
               AND (we.dispatch_not_before IS NULL \
                    OR CAST(we.dispatch_not_before AS INTEGER) <= ?1) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM pr_review_batch_members m \
                   JOIN pr_review_batches b ON b.id = m.batch_id \
                   WHERE m.execution_id = we.id AND b.quota_parked_reason IS NOT NULL \
               ) \
             ORDER BY {order}",
            EXECUTION_COLUMNS = EXECUTION_COLUMNS,
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![now], map_execution)?;
        collect_rows(rows)
    }

    /// Pre-dispatch executions the dispatcher is not walking right now: rows
    /// parked in `queued` / `waiting_dependency`, and `ready` rows still inside
    /// their `dispatch_not_before` backoff window. The board shows these
    /// cards as queued without a dispatch position.
    pub fn list_unranked_pending_executions(&self) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let sql = format!(
            "SELECT {EXECUTION_COLUMNS} \
             FROM work_executions we \
             WHERE we.status IN ('queued', 'waiting_dependency') \
                OR (we.status = 'ready' \
                    AND we.dispatch_not_before IS NOT NULL \
                    AND CAST(we.dispatch_not_before AS INTEGER) > ?1) \
             ORDER BY we.created_at ASC, we.id ASC",
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![now], map_execution)?;
        collect_rows(rows)
    }

    /// The soonest future `dispatch_not_before` among `ready` rows, as epoch
    /// seconds: the next moment a backed-off row joins the dispatcher's order
    /// without any write happening.
    pub fn next_ready_dispatch_deadline(&self) -> Result<Option<i64>> {
        let conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        conn.query_row(
            "SELECT MIN(CAST(dispatch_not_before AS INTEGER)) FROM work_executions \
             WHERE status = 'ready' AND dispatch_not_before IS NOT NULL \
               AND CAST(dispatch_not_before AS INTEGER) > ?1",
            params![now],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(Into::into)
    }

    /// Ids of the `ready` executions whose work item is at `critical`
    /// priority right now. Read once per drain pass so the gates that
    /// exempt critical rows (interactive cap, operator pause) key on the
    /// task's *current* level — a row that was queued at `high` and raised
    /// to `critical` while waiting is exempt on the very next pass.
    pub fn list_critical_ready_execution_ids(&self) -> Result<HashSet<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT we.id FROM work_executions we
             JOIN tasks t ON t.id = we.work_item_id
             WHERE we.status = 'ready' AND t.priority = ?1",
        )?;
        let rows = stmt.query_map([crate::critical_priority::PRIORITY_CRITICAL], |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<rusqlite::Result<HashSet<String>>>().map_err(Into::into)
    }

    /// Compare-and-swap `ready → claimed` so the product reconciler cannot
    /// rewrite this row while cube setup is in flight.
    ///
    /// `Won` means this caller now owns the spawn window. `AlreadyHeld` means
    /// another drain/`force_dispatch` already claimed it — do not spawn a
    /// second worker. `Rejected` means the row left `ready` (typically
    /// `waiting_dependency` after a reconciler write that won the race).
    pub fn claim_execution_for_dispatch(&self, execution_id: &str) -> Result<DispatchClaimOutcome> {
        let mut conn = self.connect()?;
        // The conflict-fix gate must be judged before the claim: once the row is
        // `claimed` it counts as a live writer and the gate switches itself off,
        // so a released or retried writer would otherwise slip past a fix that
        // was minted while it sat in the queue.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let outcome = crate::dispatch_claim::claim_execution_in_tx(&tx, &mut pending, execution_id);
        match outcome {
            Ok(outcome) => {
                commit_and_publish(tx, pending, self.event_bus())?;
                Ok(outcome)
            }
            Err(err) if err.downcast_ref::<crate::DriverAllocationRefused>().is_some() => {
                tx.commit()?;
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Revert `claimed → ready` when a drain path claimed the row and then
    /// deferred without spawning (chain hold, pool exhausted, inflight
    /// reservation lost). No-op if the row is no longer `claimed`.
    pub fn release_dispatch_claim(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE work_executions SET status = 'ready',
                 dispatch_wait_reason = CASE WHEN dispatch_wait_reason IN
                     ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_reason END,
                 dispatch_wait_since = CASE WHEN dispatch_wait_reason IN
                     ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_since END
             WHERE id = ?1 AND status = 'claimed'",
            [execution_id],
        )?;
        Ok(updated > 0)
    }

    /// Boot-only: every leftover `claimed` row belongs to a spawn task that
    /// died with the previous engine process. Revert them to `ready` so
    /// `list_ready_executions` can pick them up; the cube lease, if any,
    /// was never persisted on the row (it is written at `start_execution_run`)
    /// and is reclaimed by cube TTL / the next lease of that workspace.
    pub fn release_stale_claimed_executions(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT id FROM work_executions WHERE status = 'claimed' ORDER BY created_at ASC, id ASC")?;
        let ids: Vec<String> = stmt.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let mut released = Vec::new();
        for id in ids {
            let updated = conn.execute(
                "UPDATE work_executions SET status = 'ready',
                 dispatch_wait_reason = CASE WHEN dispatch_wait_reason IN
                     ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_reason END,
                 dispatch_wait_since = CASE WHEN dispatch_wait_reason IN
                     ('dispatching', 'leasing_workspace', 'preparing_workspace') THEN NULL ELSE dispatch_wait_since END
             WHERE id = ?1 AND status = 'claimed'",
                [&id],
            )?;
            if updated > 0 {
                tracing::warn!(
                    execution_id = %id,
                    "startup: reverted leftover claimed execution to ready (spawn died with the previous process)"
                );
                released.push(id);
            }
        }
        Ok(released)
    }

    /// Return every `work_executions` row the engine considers "in
    /// flight": status is non-terminal AND a cube workspace lease was
    /// recorded against it (`cube_lease_id IS NOT NULL`). The startup
    /// reconciler probes these against cube state to decide whether
    /// the underlying worker is still alive — without that probe, the
    /// existing `reconcile_active_dispatch` redispatches every
    /// non-terminal row blindly because the live-worker registry is
    /// empty at boot, which is the bug that produced the duplicate
    /// dispatch on 2026-05-07.
    pub fn list_in_flight_executions(&self) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition
             FROM work_executions
             WHERE status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
               AND cube_lease_id IS NOT NULL
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_execution)?;
        collect_rows(rows)
    }

    /// Local leftovers, including leases older than cube's TTL: expiry does
    /// not prove that work was preserved. Remote leases belong to their host.
    ///
    /// Read once a minute. The partial index holds only finished executions
    /// that still hold a lease, in the order returned; it is named because
    /// the planner otherwise fetches every finished execution by status.
    pub fn list_terminal_executions_holding_lease(&self) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition
             FROM work_executions INDEXED BY work_executions_terminal_lease_idx
             WHERE status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
               AND cube_lease_id IS NOT NULL
               AND COALESCE(host_id, 'local') = 'local'
               AND COALESCE((SELECT r.host_id FROM work_runs r
                             WHERE r.execution_id = work_executions.id
                             ORDER BY r.created_at DESC, r.id DESC LIMIT 1), 'local') = 'local'
             ORDER BY created_at DESC, id DESC LIMIT 100",
        )?;
        let rows = stmt.query_map([], map_execution)?;
        collect_rows(rows)
    }

    /// Narrow index scan for design-doc resolution; no execution JSON or history payloads.
    pub fn list_in_flight_repo_workspaces(&self) -> Result<HashMap<String, String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT repo_remote_url, workspace_path FROM work_executions
             WHERE status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
               AND cube_lease_id IS NOT NULL AND workspace_path IS NOT NULL
             ORDER BY created_at ASC, id ASC",
        )?;
        let mut paths = HashMap::new();
        for row in stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))? {
            let (repo, path) = row?;
            paths.entry(repo).or_insert(path);
        }
        Ok(paths)
    }

    /// Return every non-terminal `work_executions` row that recorded a
    /// `workspace_path` — the candidate set for the lost-workspace
    /// reconciler (`boss_engine::lost_workspace_sweep`).
    ///
    /// A worker parked in `running` / `waiting_human` keeps a live cube
    /// workspace checkout at `workspace_path` for the lifetime of its pane;
    /// pre-dispatch statuses (`queued` / `ready` / `waiting_dependency` /
    /// `claimed`) never have a `workspace_path` because it is only stamped at
    /// lease time. Filtering on `workspace_path IS NOT NULL AND != ''`
    /// therefore selects exactly the rows whose liveness can be judged by
    /// whether that directory still exists on disk. Unlike
    /// [`Self::list_in_flight_executions`] this does NOT require
    /// `cube_lease_id IS NOT NULL` — a row whose lease was already released
    /// but whose `workspace_path` lingers is still a valid candidate.
    pub fn list_non_terminal_executions_with_workspace(&self) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        // Read once a minute: unfinished executions are sought through the
        // status index rather than found by walking every execution.
        let unfinished = crate::recurring_read_indexes::unfinished_execution_statuses_sql();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition
             FROM work_executions INDEXED BY work_executions_ready_idx
             WHERE status IN ({unfinished})
               AND workspace_path IS NOT NULL
               AND workspace_path != ''
             ORDER BY created_at ASC, id ASC",
        ))?;
        let rows = stmt.query_map([], map_execution)?;
        collect_rows(rows)
    }

    /// Return every non-terminal `work_executions` row whose latest local
    /// `work_runs` row recorded a positive `shell_pid` — the candidate set
    /// for the pane-death reconciler (`boss_engine::dead_pane_sweep`).
    ///
    /// Distinct from [`Self::list_non_terminal_executions_with_workspace`]:
    /// that query stats `workspace_path`, which the idle-park path NULLs in
    /// the same transaction that terminalizes, so a later `session_end`
    /// readopt that restores `status=running` without restoring the path
    /// would vanish from both death sweeps at once. This query keys on the
    /// durable pid the pane-death probe actually uses, so a non-terminal
    /// execution with a dead pid is reachable even when teardown cleared
    /// its workspace columns.
    pub fn list_non_terminal_executions_with_local_shell_pid(&self) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        // Read once a minute, through the status index: see
        // `list_non_terminal_executions_with_workspace`.
        let unfinished = crate::recurring_read_indexes::unfinished_execution_statuses_sql();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition
             FROM work_executions INDEXED BY work_executions_ready_idx
             WHERE status IN ({unfinished})
               AND EXISTS (
                   SELECT 1 FROM work_runs r
                   WHERE r.id = (
                       SELECT latest.id FROM work_runs latest
                       WHERE latest.execution_id = work_executions.id
                       ORDER BY latest.created_at DESC, latest.id DESC
                       LIMIT 1
                   )
                     AND r.host_id = 'local'
                     AND r.shell_pid IS NOT NULL
                     AND r.shell_pid > 0
               )
             ORDER BY created_at ASC, id ASC",
        ))?;
        let rows = stmt.query_map([], map_execution)?;
        collect_rows(rows)
    }

    /// Return every non-terminal `revision_implementation` execution whose
    /// task is a revision in the chain rooted at `chain_root_id`.  Used by
    /// the merge poller to find in-flight revision workers to stop after
    /// the parent PR merges.  Only executions that hold a cube workspace
    /// lease are returned (same predicate as `list_in_flight_executions`).
    ///
    /// Walks with [`collect_chain_revision_ids_including_deleted`] rather
    /// than the tombstone-filtered variant for legacy archived conversions.
    /// It also finds PR-review revisions converted in place to followups:
    /// their still-running `revision_implementation` execution must be
    /// released before the row is redispatched under its new kind.
    pub fn list_active_revision_executions_for_chain(&self, chain_root_id: &str) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let revision_ids = collect_chain_revision_ids_including_deleted(&conn, chain_root_id)?;
        let mut executions = Vec::new();
        for rev_id in &revision_ids {
            let mut stmt = conn.prepare_cached(
                "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                        cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                        created_at, started_at, finished_at,
                        pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition
                 FROM work_executions
                 WHERE work_item_id = ?1
                   AND kind = 'revision_implementation'
                   AND status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                   AND cube_lease_id IS NOT NULL
                 ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([rev_id], map_execution)?;
            collect_rows(rows).map(|mut v| executions.append(&mut v))?;
        }

        // PR-review findings keep one execution-keyed work-item row across
        // the revision -> followup transition. Once converted, the row is no
        // longer reachable through the revision-chain walk above, but a WIP
        // revision implementation may still hold its lease until the merge
        // poller's post-transaction stop step. Origin short-id provenance
        // ties that converted row back to this chain root without relying on
        // its title or finding count.
        let root = query_task(&conn, chain_root_id)?;
        if let Some((root_short_id, product_id)) = root.and_then(|task| task.short_id.map(|id| (id, task.product_id))) {
            let sql = format!(
                "SELECT e.id, e.work_item_id, e.kind, e.status, e.repo_remote_url, e.cube_repo_id,
                        e.cube_lease_id, e.cube_workspace_id, e.workspace_path, e.priority,
                        e.preferred_workspace_id, e.created_at, e.started_at, e.finished_at,
                        e.pre_start_failure_count, e.dispatch_not_before, e.pr_url, e.pr_head_before,
                        e.prefer_is_soft, e.worker_branch_prefix, e.transient_failure_count,
                        e.allow_dirty, e.branch_naming, e.dispatch_wait_reason, e.dispatch_wait_since,
                        e.driver_runtime_state, e.driver, e.model, e.effort_level, e.pr_head_after, e.last_error, e.superseded_by_pr, e.host_id, e.dispatch_wait_blocker_id, e.created_via, e.launch_failed, e.force_launched, e.operator_forced_admission, e.progression_disposition
                 FROM work_executions e
                 JOIN tasks t ON t.id = e.work_item_id
                 WHERE t.kind IN ('chore', 'followup')
                   AND t.origin_task_short_id = ?1
                   AND t.product_id = ?2
                   AND t.created_via GLOB '{pr_review}*'
                   AND e.kind = 'revision_implementation'
                   AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                   AND e.cube_lease_id IS NOT NULL
                 ORDER BY e.created_at ASC, e.id ASC",
                pr_review = CREATED_VIA_PR_REVIEW_PREFIX,
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(params![root_short_id, product_id], map_execution)?;
            collect_rows(rows).map(|mut v| executions.append(&mut v))?;
        }
        Ok(executions)
    }

    /// Cancel the single-reviewer `pr_review` executions still pending or
    /// running for a chain whose PR merged or closed: the chain root's own and
    /// those of its revisions. Reviewers that belong to a review batch are
    /// left to the batch path: pre-merge batches are failed by
    /// [`Self::fail_pre_merge_review_batches_for_ended_pr`], and a post-merge
    /// batch reviews the landed code on purpose. Returns the cancelled
    /// execution ids so the caller can release their panes and leases. The
    /// reason is stamped on a never-started reviewer's `last_error` so the
    /// cancelled row says why. An
    /// execution already bound to a different PR (a replacement under the same
    /// root) is kept.
    pub fn cancel_single_pr_reviews_for_chain(
        &self,
        chain_root_id: &str,
        pr_url: &str,
        reason: &str,
    ) -> Result<Vec<String>> {
        let execution_ids: Vec<String> = {
            let conn = self.connect()?;
            let mut work_item_ids = collect_chain_revision_ids_including_deleted(&conn, chain_root_id)?;
            work_item_ids.push(chain_root_id.to_owned());
            let mut stmt = conn.prepare_cached(
                "SELECT e.id, e.pr_url
                 FROM work_executions e
                 WHERE e.work_item_id = ?1
                   AND e.kind = 'pr_review'
                   AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                   AND NOT EXISTS (SELECT 1 FROM pr_review_batch_members m WHERE m.execution_id = e.id)
                 ORDER BY e.created_at ASC, e.id ASC",
            )?;
            let mut ids = Vec::new();
            for work_item_id in &work_item_ids {
                let rows = stmt.query_map([work_item_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })?;
                for (id, bound_pr_url) in rows.collect::<rusqlite::Result<Vec<_>>>()? {
                    let other_pr = bound_pr_url
                        .as_deref()
                        .is_some_and(|url| !url.is_empty() && !crate::merge_evidence::same_binding(url, pr_url));
                    if !other_pr {
                        ids.push(id);
                    }
                }
            }
            ids
        };
        let mut cancelled = Vec::new();
        for execution_id in execution_ids {
            match self.cancel_execution_with(
                &execution_id,
                CancelExecutionOpts::builder()
                    .reason(reason)
                    .record_failure_reason(true)
                    .build(),
            ) {
                Ok(_) => cancelled.push(execution_id),
                Err(err) => tracing::warn!(
                    execution_id = %execution_id,
                    chain_root_id,
                    ?err,
                    "failed to cancel a pending PR review of an ended PR; continuing with the rest",
                ),
            }
        }
        Ok(cancelled)
    }

    pub fn reconcile_product_executions(&self, product_id: &str) -> Result<ExecutionReconcileResult> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let _product = query_product(&tx, product_id).require("product", product_id)?;
        let _projects = list_projects_for_product(&tx, product_id)?;
        let tasks = list_tasks_for_product(&tx, product_id)?;
        let mut result = ExecutionReconcileResult::default();
        let mut pending = PendingEvents::new();

        reconcile_tasks(&tx, &mut pending, &mut result, tasks, None)?;

        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(result)
    }

    pub fn start_execution_run(
        &self,
        execution_id: &str,
        agent_id: &str,
        cube_repo_id: &str,
        cube_lease_id: &str,
        cube_workspace_id: &str,
        workspace_path: &str,
    ) -> Result<(WorkExecution, WorkRun)> {
        // Default to the local host. The distributed-execution dispatch
        // path (`schedule_execution`) calls `start_execution_run_on_host`
        // with the host the scheduler picked; every other caller is a
        // local-only run and inherits the `'local'` default.
        self.start_execution_run_on_host(
            execution_id,
            agent_id,
            cube_repo_id,
            cube_lease_id,
            cube_workspace_id,
            workspace_path,
            "local",
        )
    }

    /// Host-aware variant of [`Self::start_execution_run`]. Persists the
    /// scheduler-selected `host_id` onto both the new `work_runs` row and
    /// the `work_executions` row (per the distributed-execution design's
    /// "Storage Additions": the execution's `host_id` is "populated when a
    /// run first picks a host"; `work_runs.host_id` is the durable
    /// per-run attribution). `host_id = "local"` reproduces the historical
    /// behaviour exactly.
    #[allow(clippy::too_many_arguments)]
    pub fn start_execution_run_on_host(
        &self,
        execution_id: &str,
        agent_id: &str,
        cube_repo_id: &str,
        cube_lease_id: &str,
        cube_workspace_id: &str,
        workspace_path: &str,
        host_id: &str,
    ) -> Result<(WorkExecution, WorkRun)> {
        self.start_execution_run_on_host_with_tmux_hosting(
            execution_id,
            agent_id,
            cube_repo_id,
            cube_lease_id,
            cube_workspace_id,
            workspace_path,
            host_id,
            false,
        )
    }

    /// Host-aware run start with the hosting mode snapshot written atomically
    /// with the run row, before any pane spawn is attempted.
    #[allow(clippy::too_many_arguments)]
    pub fn start_execution_run_on_host_with_tmux_hosting(
        &self,
        execution_id: &str,
        agent_id: &str,
        cube_repo_id: &str,
        cube_lease_id: &str,
        cube_workspace_id: &str,
        workspace_path: &str,
        host_id: &str,
        tmux_hosted: bool,
    ) -> Result<(WorkExecution, WorkRun)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if !execution.status.can_begin_run() {
            bail!(
                "execution {execution_id} is not ready and cannot start a run from status `{}`",
                execution.status
            );
        }

        let mut pending = PendingEvents::new();
        if crate::dispatch_claim::demote_gated_execution(&tx, &mut pending, execution_id)? {
            commit_and_publish(tx, pending, self.event_bus())?;
            return Err(PrerequisiteDispatchHold.into());
        }

        let now = now_string();
        let updated = tx.execute(
            "UPDATE work_executions
             SET status = 'running',
                 cube_repo_id = ?2,
                 cube_lease_id = ?3,
                 lease_confirmed_at_millis = ?8,
                 cube_lease_generation = NULL,
                 cube_workspace_id = ?4,
                 workspace_path = ?5,
                 host_id = ?7,
                 started_at = COALESCE(started_at, ?6),
                 dispatch_wait_reason = NULL,
                 dispatch_wait_since = NULL,
                 dispatch_wait_blocker_id = NULL,
                 finished_at = NULL,
                 last_error = NULL
             WHERE id = ?1
               AND status IN ('ready', 'claimed')",
            params![
                execution_id,
                cube_repo_id,
                cube_lease_id,
                cube_workspace_id,
                workspace_path,
                now,
                host_id,
                (boss_engine_utils::epoch_time::now_epoch_ms() as i64)
            ],
        )?;
        if updated == 0 {
            let current = query_execution(&tx, execution_id).require("execution", execution_id)?;
            bail!(
                "execution {execution_id} is not ready and cannot start a run from status `{}`",
                current.status
            );
        }

        // Auto-advance the work item's kanban status to `active` so
        // the card moves into the Doing column when work begins.
        // Only applies to tasks/chores; products and projects use a
        // different status vocabulary and aren't rendered on the
        // kanban. Don't downgrade items already in `done` or
        // `archived` — manual transitions win.
        //
        // `in_review` needs a narrower guard than a blanket exclusion.
        // A row in Review owns an open PR. For a non-revision
        // base (chore/project_task/task), implementation work must ride a
        // `kind=revision` task on the base's branch — the base itself must
        // never re-appear in Doing for an implementation redispatch, and
        // that includes a `pr_review` execution starting against it: once a
        // row has reached `in_review` it stays there for as long as work
        // continues against its PR — including while an automated review
        // pass runs — per `tools/boss/docs/designs/work-kanban.md`'s
        // cycle-root status contract. The row leaves `in_review` only on a
        // genuine terminal outcome or an explicit human action, never
        // because a reviewer started. (A `pr_review` execution CAN still
        // hold a row that has not yet reached `in_review` — see
        // `work/pr_flow.rs`'s `PendingReview` outcome — that is a
        // one-directional hold, not licence to reverse it here.)
        //
        // A revision task is different: its own re-dispatch IS the
        // sanctioned continuation, and revision rows themselves rest
        // in `in_review` between attempts (e.g. `reconcile_revision`
        // settling a row once its spawning CI/conflict attempt
        // retires, or a worker that exited without pushing) —
        // blocking those from ever reaching `active` again strands a
        // live worker with no Doing card anywhere on the board. So the
        // guard is lifted only for `kind = 'revision'`, and only when
        // the revision has no non-terminal revision child of its own.
        //
        // After flat-parentage every revision's `parent_task_id` is the chain
        // root (never another revision), so the child check below is a
        // no-op for well-formed data — siblings are sequenced by the
        // chain-tail dependency gate, not nested parents. The check is
        // retained for residual pre-migration nested rows until the
        // flatten migration has run on every open DB.
        //
        // This relaxation also narrows the reverse transition (`active`
        // back to `in_review`) to two specific paths:
        // `record_worker_pr_completion` on a PR-completion signal, and
        // `reconcile_revision_execution`'s settle for conflict/CI-fix
        // revisions. A human/reviewer-created revision that reaches
        // `active` via this guard and then has its worker die without a
        // Stop or a push has no path back to `in_review` — it will sit
        // in `active` and surface via the orphan-active sweep instead of
        // as a static Review card. This is an accepted trade-off (the
        // old blanket guard's incidental loop-halt for that specific
        // failure mode is given up in exchange for the live worker
        // actually showing on the kanban), not a defect in this query.
        // Status, autostart, and the dispatch-failure clear are one operation
        // so the related writes share an `operation_id`.
        let run_start_operation = crate::task_status_audit::begin_operation_on(&tx)?;
        crate::task_status_audit::execute(
            &tx,
            crate::task_status_audit::START_EXECUTION_RUN_BASIS,
            "engine",
            "UPDATE tasks
             SET status = 'active',
                 updated_at = ?2
             WHERE id = ?1
               AND deleted_at IS NULL
               AND status NOT IN ('done', 'archived', 'blocked')
               AND (
                 status != 'in_review'
                 OR (
                     kind = 'revision'
                     AND NOT EXISTS (
                         SELECT 1 FROM tasks child
                         WHERE child.parent_task_id = ?1
                           AND child.kind = 'revision'
                           AND child.deleted_at IS NULL
                           AND child.status NOT IN ('done', 'archived')
                     )
                 )
               )",
            params![execution.work_item_id, now],
        )?;

        // `autostart` is cleared here (single-shot semantics): once a row
        // has ever had a run start against it, the flag is consumed so that
        // moving the card back to Backlog later does not trigger re-dispatch
        // by the reconciler or orphan-active sweep. This is mostly, but not
        // entirely, independent of the status-advance guard above: a
        // `pr_review` execution starting against an `in_review` row still
        // consumes `autostart` even though that row's status does not move.
        // Every other execution kind leaves `autostart` intact on an
        // `in_review` row.
        // But a `kind = 'revision'` row in `in_review` with a live
        // non-terminal revision child of its own is a case the status guard
        // above explicitly refuses to act on (a duplicate/stray run must
        // not touch a row that already has a live child) — no run was
        // sanctioned to start against *this* row, so `autostart` must stay
        // intact for it too. The guards differ only in the `pr_review`
        // disjunct and must remain symmetric.
        crate::task_status_audit::execute(
            &tx,
            crate::task_status_audit::START_EXECUTION_RUN_BASIS,
            "engine",
            "UPDATE tasks
             SET autostart = 0,
                 updated_at = ?2
             WHERE id = ?1
               AND deleted_at IS NULL
               AND status NOT IN ('done', 'archived', 'blocked')
               AND (
                 status != 'in_review'
                 OR ?3 = 'pr_review'
                 OR (kind = 'revision' AND NOT EXISTS (
                     SELECT 1 FROM tasks child
                     WHERE child.parent_task_id = ?1
                       AND child.kind = 'revision'
                       AND child.deleted_at IS NULL
                       AND child.status NOT IN ('done', 'archived')
                 ))
               )",
            params![execution.work_item_id, now, execution.kind.as_str()],
        )?;

        // A run is starting for this work item, which refutes the one thing
        // `dispatch_failed_reason` asserts: that the engine could not get an
        // execution running for it. Clear the stamp so the card's red
        // "Failed to start — …" banner comes down.
        //
        // Before this, the columns were cleared in exactly one place —
        // `request_execution_in_tx_with_live_check` — so only a deliberate
        // re-dispatch through *that* function lowered the banner. Every other
        // way an item resumes (the reconciler minting an execution, a
        // `pr_review` / `revision_implementation` / `ci_remediation`
        // execution dispatched by the review pipeline) left it stamped
        // forever: an item could reach Merging with a bound PR and four
        // completed revisions while still showing a lease failure from hours
        // earlier. Hooking the run start instead of any one dispatch caller
        // means the rule holds for every path, present and future.
        //
        // Guarded on `dispatch_failed_reason IS NOT NULL` so it is a no-op
        // for the overwhelming majority of starts, and deliberately NOT
        // guarded on kanban status: the banner is about dispatch, not about
        // which lane the card sits in. `crate::attention_reconcile_sweep`
        // runs the same clear as a periodic backstop, for rows stamped by an
        // engine process that predates this call.
        crate::task_status_audit::execute(
            &tx,
            crate::task_status_audit::START_EXECUTION_RUN_BASIS,
            "engine",
            "UPDATE tasks
             SET dispatch_failed_reason = NULL,
                 dispatch_failed_error  = NULL,
                 dispatch_failed_at     = NULL
             WHERE id = ?1
               AND dispatch_failed_reason IS NOT NULL",
            params![execution.work_item_id],
        )?;
        if execution.kind == ExecutionKind::RevisionImplementation {
            let _ = crate::parent_revision_reconcile::reconcile_parent_in_review_for_active_revision_in_tx(
                &mut pending,
                &tx,
                &execution.work_item_id,
                "engine",
                crate::task_status_audit::START_EXECUTION_RUN_BASIS,
                crate::parent_revision_reconcile::ParentRevisionReconcileMode::Passive,
            )?;
        }
        run_start_operation.end()?;

        let run_id = next_id("run");
        tx.execute(
            "INSERT INTO work_runs (
                id, execution_id, agent_id, status, error_text, result_summary, transcript_path,
                artifacts_path, created_at, started_at, finished_at, host_id, tmux_hosted, cube_workspace_id
             ) VALUES (?1, ?2, ?3, 'active', NULL, NULL, NULL, NULL, ?4, ?4, NULL, ?5, ?6, ?7)",
            params![
                run_id,
                execution_id,
                agent_id,
                now,
                host_id,
                tmux_hosted,
                cube_workspace_id
            ],
        )?;

        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let overflow = personas::allocate(&tx, &run_id)?;
        let run = query_run(&tx, &run_id)?.with_context(|| format!("missing run after insert: {run_id}"))?;
        // Reuse the buffer that parent reconcile (and any earlier staging in
        // this transaction) already filled. A second `PendingEvents::new()`
        // here would drop the parent's board update on commit.
        stage_execution_status_changed(&mut pending, &execution);
        commit_and_publish(tx, pending, self.event_bus())?;
        self.record_persona_overflow(u64::from(overflow));
        Ok((execution, run))
    }

    /// Record the head SHA of the chore's bound PR captured at run
    /// start. Used by the Stop-boundary SHA-delta gate to decide
    /// whether a resume run actually contributed to the bound PR
    /// before falling through to the `PROBE_NO_PR` nudge. Idempotent;
    /// callers may invoke once per execution start (or skip when no
    /// PR is bound). Empty `sha` is rejected — pass `None` semantics
    /// by simply not calling.
    /// Stamp the "stop event was observed" marker for this execution.
    /// Called by `on_stop_inner` the first time a Stop event fires.
    /// The SHA-delta gate in `recheck_for_pr` checks this before running
    /// for `revision_implementation` executions: the gate must only fire
    /// *after* a Stop has been seen (as a recovery path for transient
    /// failures), never while the revision worker is still running
    /// between turns. Idempotent.
    pub fn set_execution_stop_seen(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE work_executions SET stop_seen = 1 WHERE id = ?1",
            params![execution_id],
        )?;
        Ok(())
    }

    /// Persist the opaque [`boss_protocol::DriverRuntimeState`] returned by
    /// [`boss_engine_driver::AgentDriver::provision_workspace`] onto the
    /// execution row. Survives engine restart, orphan recovery, and
    /// workspace release (`clear_execution_workspace` deliberately leaves
    /// this column alone). Pass `None` to clear a previously recorded
    /// value (idempotent teardown of Claude-shaped drivers that return
    /// no state typically never calls this).
    pub fn set_driver_runtime_state(
        &self,
        execution_id: &str,
        state: Option<&boss_protocol::DriverRuntimeState>,
    ) -> Result<()> {
        let conn = self.connect()?;
        let json = match state {
            Some(s) => Some(serde_json::to_string(s).context("serialize driver_runtime_state")?),
            None => None,
        };
        let affected = conn.execute(
            "UPDATE work_executions SET driver_runtime_state = ?2 WHERE id = ?1",
            params![execution_id, json],
        )?;
        if affected == 0 {
            bail!("unknown execution: {execution_id}");
        }
        Ok(())
    }

    /// Load the opaque driver-owned runtime state for `execution_id`.
    /// `None` when the row is missing, the column is NULL (Claude /
    /// pre-migration), or the stored JSON fails to parse (treated as
    /// absent so a corrupt blob cannot block teardown).
    pub fn get_driver_runtime_state(&self, execution_id: &str) -> Result<Option<boss_protocol::DriverRuntimeState>> {
        let conn = self.connect()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT driver_runtime_state FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(raw.and_then(|s| serde_json::from_str::<boss_protocol::DriverRuntimeState>(&s).ok()))
    }

    /// Every execution that still has a non-empty `driver_runtime_state`
    /// blob — the input set for driver-owned home retention (Codex
    /// per-run `CODEX_HOME` reclaim). Includes both live and terminal
    /// rows; the caller classifies liveness from `status`. Does not
    /// invent paths by scanning a provider home.
    pub fn list_executions_with_driver_runtime_state(&self) -> Result<Vec<WorkExecution>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition
             FROM work_executions
             WHERE driver_runtime_state IS NOT NULL
               AND driver_runtime_state != ''
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_execution)?;
        collect_rows(rows)
    }

    /// Return `true` if `on_stop_inner` has been called at least once for
    /// this execution (i.e. the `stop_seen` flag is set). Returns `false`
    /// for unknown execution IDs (treat as not seen, gate stays closed).
    pub fn execution_stop_seen(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let seen: Option<i64> = conn
            .query_row(
                "SELECT stop_seen FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(seen.unwrap_or(0) != 0)
    }

    /// Forget the recorded `pr_head_before`, so a stale snapshot from an
    /// earlier attempt cannot become the floor of a later one.
    pub fn clear_execution_pr_head_before(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions SET pr_head_before = NULL WHERE id = ?1",
            params![execution_id],
        )?;
        if affected == 0 {
            bail!("unknown execution: {execution_id}");
        }
        Ok(())
    }

    pub fn set_execution_pr_head_before(&self, execution_id: &str, sha: &str) -> Result<()> {
        if sha.is_empty() {
            bail!("set_execution_pr_head_before: sha must be non-empty");
        }
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions SET pr_head_before = ?2 WHERE id = ?1",
            params![execution_id, sha],
        )?;
        if affected == 0 {
            bail!("unknown execution: {execution_id}");
        }
        Ok(())
    }

    /// Stamp `revision_stop_contributed_head` to record that
    /// `on_stop_inner`'s SHA-delta `Contributed` arm observed `sha` as the
    /// current PR head for a `revision_implementation` execution. Used by
    /// `recheck_for_pr` as the exact-head recovery gate: it only finalizes when the
    /// current head matches this stamped value — not on any arbitrary head
    /// movement from a concurrently-active parent worker.
    ///
    /// The column is also what releases a revision held for review: the
    /// batch that settles this head advances every revision whose latest
    /// completed run carries it. Review admission records it on a finished
    /// run for that purpose (see `review_batches::record_awaited_review_head_in_tx`).
    pub fn set_revision_stop_contributed_head(&self, execution_id: &str, sha: &str) -> Result<()> {
        if sha.is_empty() {
            bail!("set_revision_stop_contributed_head: sha must be non-empty");
        }
        let conn = self.connect()?;
        conn.execute(
            "UPDATE work_executions SET revision_stop_contributed_head = ?2 WHERE id = ?1",
            params![execution_id, sha],
        )?;
        Ok(())
    }

    /// Record the observed delivery head before evaluating later gates. This
    /// is evidence of publication, not proof that mergeability passed.
    pub fn record_execution_pr_head_after(&self, execution_id: &str, sha: &str) -> Result<()> {
        if sha.trim().is_empty() {
            bail!("record_execution_pr_head_after: sha must be non-empty");
        }
        self.connect()?.execute(
            "UPDATE work_executions SET pr_head_after = ?2 WHERE id = ?1",
            params![execution_id, sha],
        )?;
        Ok(())
    }

    /// Return the `revision_stop_contributed_head` value for `execution_id`,
    /// or `None` if it has never been set (on_stop_inner has not yet observed
    /// a `Contributed` outcome for this execution).
    pub fn get_revision_stop_contributed_head(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let head: Option<String> = conn
            .query_row(
                "SELECT revision_stop_contributed_head FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(head)
    }

    /// Stamp `pr_head_baseline_absorbed` for `execution_id`, recording that
    /// `on_stop_inner`'s parent-push suppression path has rewritten
    /// `pr_head_before` to a head movement it attributed to the
    /// concurrently-active parent worker rather than to this revision's own
    /// push. Never cleared for the life of the execution — once the
    /// baseline has been absorbed once, every later SHA-delta comparison is
    /// against that rewritten value, not the dispatch-time head, for good.
    pub fn mark_execution_pr_head_baseline_absorbed(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE work_executions SET pr_head_baseline_absorbed = 1 WHERE id = ?1",
            params![execution_id],
        )?;
        Ok(())
    }

    /// Whether `pr_head_before` has ever been rewritten by the parent-push
    /// suppression path for `execution_id` — see
    /// [`Self::mark_execution_pr_head_baseline_absorbed`]. `false` for any
    /// execution that has never gone through that path (including
    /// pre-migration rows, which default to 0).
    pub fn execution_pr_head_baseline_absorbed(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let absorbed: Option<i64> = conn
            .query_row(
                "SELECT pr_head_baseline_absorbed FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(absorbed.unwrap_or(0) != 0)
    }

    /// Snapshot the bound PR's description/body captured at run start.
    /// Baseline for the metadata-only CI-fix finalize gate (issue #1252):
    /// `on_stop` diffs the live body against this to detect an
    /// operator-visible PR-metadata delta. Unlike
    /// [`Self::set_execution_pr_head_before`] an *empty* body is a valid
    /// snapshot (a PR can legitimately start with no description, and a
    /// worker that adds one is a real delta), so empty input is stored as
    /// the empty string rather than rejected. `NULL` (never called) means
    /// "no baseline" and the gate treats it as inapplicable.
    pub fn set_execution_pr_body_before(&self, execution_id: &str, body: &str) -> Result<()> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions SET pr_body_before = ?2 WHERE id = ?1",
            params![execution_id, body],
        )?;
        if affected == 0 {
            bail!("unknown execution: {execution_id}");
        }
        Ok(())
    }

    /// Read the PR body snapshot captured at run start, or `None` when no
    /// snapshot was taken (new-PR flow, fetch failure, pre-migration row).
    pub fn get_execution_pr_body_before(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let body: Option<String> = conn
            .query_row(
                "SELECT pr_body_before FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(body)
    }

    /// Snapshot the bound PR's title captured at run start, alongside
    /// [`Self::set_execution_pr_body_before`] — same call site
    /// (`execution_started`), same baseline semantics: `boss pr body`
    /// returns both so a worker doing read-modify-write on the description
    /// can see the title without a `gh pr view` round trip.
    pub fn set_execution_pr_title_before(&self, execution_id: &str, title: &str) -> Result<()> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions SET pr_title_before = ?2 WHERE id = ?1",
            params![execution_id, title],
        )?;
        if affected == 0 {
            bail!("unknown execution: {execution_id}");
        }
        Ok(())
    }

    /// Read the PR title snapshot captured at run start, or `None` when no
    /// snapshot was taken (new-PR flow, fetch failure, pre-migration row).
    pub fn get_execution_pr_title_before(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let title: Option<String> = conn
            .query_row(
                "SELECT pr_title_before FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(title)
    }

    /// Stamp the "metadata delta observed at a clean Stop boundary" marker
    /// for the metadata-only CI-fix finalize gate (issue #1252). Set ONLY
    /// by the on-Stop handler — never the merge poller — so it is positive
    /// evidence that the worker reached a real Stop boundary (a dead /
    /// cut-off worker emits no Stop hook and so never gets marked) AND
    /// produced an operator-visible PR-metadata change. The merge poller
    /// gates its metadata-only finalize on this marker plus green CI,
    /// which is what prevents the #1262 regression (finalizing a worker
    /// that contributed nothing). Idempotent.
    pub fn mark_execution_metadata_fix_confirmed(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE work_executions SET metadata_fix_confirmed_at = ?2 WHERE id = ?1",
            params![execution_id, now_string()],
        )?;
        if affected == 0 {
            bail!("unknown execution: {execution_id}");
        }
        Ok(())
    }

    /// Whether the metadata-only CI-fix marker has been stamped on this
    /// execution (see [`Self::mark_execution_metadata_fix_confirmed`]).
    /// The merge poller consults this before finalizing a revision whose
    /// bound PR head never moved.
    pub fn execution_metadata_fix_confirmed(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let at: Option<String> = conn
            .query_row(
                "SELECT metadata_fix_confirmed_at FROM work_executions WHERE id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(at.map(|s| !s.is_empty()).unwrap_or(false))
    }

    pub fn fail_execution_start(
        &self,
        execution_id: &str,
        agent_id: &str,
        cube_repo_id: Option<&str>,
        error_text: &str,
    ) -> Result<(WorkExecution, WorkRun)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if !execution.status.can_begin_run() {
            bail!(
                "execution {execution_id} is not ready and cannot fail startup from status `{}`",
                execution.status
            );
        }
        let from_status = execution.status.clone();

        let now = now_string();
        let normalized_error = normalize_optional_text(Some(error_text.to_owned()))
            .unwrap_or_else(|| "execution failed to start".to_owned());
        tx.execute(
            "UPDATE work_executions
             SET status = 'failed',
                 cube_repo_id = COALESCE(?2, cube_repo_id),
                 finished_at = ?3,
                 dispatch_wait_reason = NULL,
                 dispatch_wait_since = NULL,
                 last_error = COALESCE(NULLIF(TRIM(last_error), ''), ?4)
             WHERE id = ?1",
            params![execution_id, cube_repo_id, now, normalized_error],
        )?;

        let run_id = next_id("run");
        tx.execute(
            "INSERT INTO work_runs (
                id, execution_id, agent_id, status, error_text, result_summary, transcript_path,
                artifacts_path, created_at, started_at, finished_at
             ) VALUES (?1, ?2, ?3, 'failed', ?4, NULL, NULL, NULL, ?5, ?5, ?5)",
            params![run_id, execution_id, agent_id, normalized_error, now],
        )?;

        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let run = query_run(&tx, &run_id)?.with_context(|| format!("missing run after insert: {run_id}"))?;
        // Canonical terminalization trace — see `mark_execution_orphaned`.
        tracing::warn!(
            execution_id = %execution_id,
            work_item_id = %execution.work_item_id,
            from_status = %from_status,
            to_status = %execution.status,
            reason = %error_text,
            "execution terminalized: fail start",
        );
        let mut pending = PendingEvents::new();
        stage_execution_terminal(&mut pending, &tx, execution_id, &execution.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok((execution, run))
    }

    pub fn finish_execution_run(
        &self,
        input: FinishExecutionRunInput,
    ) -> Result<(WorkExecution, WorkRun, Option<WorkAttentionItem>)> {
        let FinishExecutionRunInput {
            execution_id,
            run_id,
            execution_status,
            run_status,
            result_summary,
            error_text,
            clear_workspace_lease,
            increment_pre_start_failure_count,
            launch_failed,
            record_last_error,
            worker_failure_basis,
            attention,
        } = input;
        // Re-borrow the owned fields as the &str/Option<&str> shapes the
        // transaction body was written against, so the SQL below is unchanged.
        let execution_id = execution_id.as_str();
        let run_id = run_id.as_str();
        let run_status = run_status.as_str();
        let result_summary = result_summary.as_deref();
        let error_text = error_text.as_deref();

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        // `is_live()` (`Running` or `WaitingHuman`), not `== Running`: every
        // sibling terminalizer that can finish a run out from under a worker
        // — `record_worker_pr_completion`, `record_worker_no_op_completion`,
        // `record_worker_failure` — already gates on `is_live()`.
        // Gating this one function on the narrower `Running` alone let a
        // `waiting_human` execution (live, pane possibly still alive) fall
        // between the two: reapable by neither, because every path that
        // could otherwise reach it required a *dead* pane. No current caller
        // passes a current status other than `Running` (each starts one via
        // `start_execution_run[_on_host]`, which always leaves it there), so
        // this only closes the gap for future/other callers — it changes no
        // existing caller's behaviour.
        if !execution.status.is_live() {
            bail!(
                "execution {execution_id} is not live and cannot finish a run from status `{}`",
                execution.status
            );
        }

        let run = query_run(&tx, run_id).require("run", run_id)?;
        if run.execution_id != execution_id {
            bail!("run {run_id} does not belong to execution {execution_id}");
        }
        if run.status != "active" {
            bail!(
                "run {run_id} is not active and cannot be finished from status `{}`",
                run.status
            );
        }

        let now = now_string();
        let execution_finished_at = if execution_status.is_terminal() {
            Some(now.as_str())
        } else {
            None
        };
        let normalized_result_summary = normalize_optional_text(result_summary.map(str::to_owned));
        let normalized_error_text = normalize_optional_text(error_text.map(str::to_owned));
        let effective_execution_error = if execution_status == ExecutionStatus::Failed {
            Some(
                normalized_error_text
                    .clone()
                    .or_else(|| normalized_result_summary.clone())
                    .unwrap_or_else(|| "execution failed".to_owned()),
            )
        } else if record_last_error {
            normalized_error_text.clone()
        } else {
            None
        };
        let effective_run_error = if execution_status == ExecutionStatus::Failed || run_status == "failed" {
            normalized_error_text
                .clone()
                .or_else(|| effective_execution_error.clone())
        } else {
            normalized_error_text.clone()
        };
        let should_record_last_error = record_last_error || execution_status == ExecutionStatus::Failed;
        let fail_review_guide_attempt = record_last_error
            && execution.kind == ExecutionKind::PrReviewGuide
            && execution_status.is_terminal()
            && execution_status != ExecutionStatus::Completed;

        // The caller picks the terminal status; when it is `abandoned` the
        // ledger records this writer as the cause. Worker-failure parking
        // below shares this operation so the status demotion is listed
        // with the abandonment.
        let operation = crate::task_status_audit::begin_operation_on(&tx)?;
        crate::task_status_audit::abandon(
            &tx,
            crate::task_status_audit::abandon_cause::RUN_FINISHED_ABANDONED,
            "UPDATE work_executions
             SET status = ?2,
                 cube_lease_id = CASE WHEN ?3 THEN NULL ELSE cube_lease_id END,
                 cube_workspace_id = CASE WHEN ?3 THEN NULL ELSE cube_workspace_id END,
                 workspace_path = CASE WHEN ?3 THEN NULL ELSE workspace_path END,
                 finished_at = CASE WHEN ?4 IS NOT NULL THEN COALESCE(finished_at, ?4) ELSE NULL END,
                 pre_start_failure_count = pre_start_failure_count + CASE WHEN ?5 THEN 1 ELSE 0 END,
                 launch_failed = ?8,
                 last_error = CASE WHEN ?7 THEN COALESCE(?6, last_error) ELSE last_error END
             WHERE id = ?1",
            params![
                execution_id,
                execution_status.as_str(),
                clear_workspace_lease,
                execution_finished_at,
                increment_pre_start_failure_count,
                effective_execution_error.as_deref(),
                should_record_last_error,
                launch_failed,
            ],
        )?;

        tx.execute(
            "UPDATE work_runs
             SET status = ?2,
                 error_text = ?3,
                 result_summary = ?4,
                 finished_at = COALESCE(finished_at, ?5)
             WHERE id = ?1",
            params![run_id, run_status, effective_run_error, normalized_result_summary, now,],
        )?;

        let attention_item = if let Some(input) = attention {
            // `finish_execution_run` only ever attaches to the
            // execution it just finished. The caller threading a
            // `work_item_id` instead is a bug — the work-item-scoped
            // attention path goes through `create_attention_item`.
            if input.work_item_id.is_some() {
                bail!(
                    "finish_execution_run attention payload must not set work_item_id (got {:?})",
                    input.work_item_id
                );
            }
            let provided = input.execution_id.as_deref().unwrap_or(execution_id);
            if provided != execution_id {
                bail!("attention item execution `{provided}` does not match finished execution `{execution_id}`",);
            }

            // Routed through `insert_attention_item_row` (rather than a
            // bespoke raw INSERT) so this filer gets the same
            // `require_registered_attention_kind` coverage and `last_raised_at`
            // stamping as every other path — see `work/attention_filing.rs`.
            let resolved_input = CreateAttentionItemInput {
                execution_id: Some(execution_id.to_owned()),
                ..input
            };
            Some(crate::workitems::insert_attention_item_row(&tx, &resolved_input)?)
        } else {
            None
        };

        if let Some(basis) = worker_failure_basis {
            crate::pr_flow::park_task_for_worker_failure_basis(
                &tx,
                &execution.work_item_id,
                normalized_error_text.as_deref().unwrap_or(""),
                basis,
                &now,
                None,
            )?;
        }

        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let run = query_run(&tx, run_id).require("run", run_id)?;
        let mut pending = PendingEvents::new();
        if worker_failure_basis.is_some() {
            crate::pr_flow::cascade_dependents_if_worker_failed(&mut pending, &tx, &execution.work_item_id, &now)?;
        }
        operation.end()?;
        if execution_status.is_terminal() {
            // Canonical terminalization trace — see `mark_execution_orphaned`.
            tracing::warn!(
                execution_id = %execution_id,
                work_item_id = %execution.work_item_id,
                from_status = %ExecutionStatus::Running,
                to_status = %execution_status,
                reason = "finish_execution_run",
                "execution terminalized: run finish",
            );
            stage_execution_terminal(&mut pending, &tx, execution_id, &execution.work_item_id)?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        drop(conn);
        if fail_review_guide_attempt
            && let Some(reason) = normalized_error_text.as_deref()
            && let Err(err) =
                self.finish_pr_review_guide_attempt_for_terminal_execution(execution_id, execution_status, reason, true)
        {
            tracing::warn!(
                execution_id = %execution_id,
                ?err,
                "review-guide: finished the run as a pre-start failure but failed to fail the bound attempt",
            );
        }
        Ok((execution, run, attention_item))
    }

    /// Unconditionally drive a pane-parked execution (`running` or
    /// `waiting_human`) to the `completed` terminal status, for a Stop-hook
    /// finalizer whose worker's real decision (a triage marker, an
    /// answer-agent reply) is resolved well after the pane's *spawn* already
    /// completed.
    ///
    /// Why this exists instead of routing through [`Self::finish_execution_run`]
    /// via [`Self::active_run_ids_for_execution`]: `PaneSpawnRunner` records
    /// the spawn itself as the run's completion the instant the pane comes up
    /// — leaving the execution live in `running` with the run's `finished_at`
    /// already stamped (see `RunWaitState::WorkerPaneAlive`). By the time the
    /// worker's actual Stop hook fires, `work_runs` normally has no row with
    /// `finished_at IS NULL` left to find, so a finalizer that only closes
    /// "active" runs is a silent no-op — the execution stays live forever,
    /// and the pane-death sweep later "reconciles" it a second time with a
    /// misleading pane-died detail (the double-finalize this closes). This
    /// instead closes any run that happens to still be open (the rarer
    /// multi-turn/nudge case) and unconditionally transitions the execution
    /// row itself, both in one transaction.
    ///
    /// Idempotent: returns `Ok(None)` without writing anything if the
    /// execution is already terminal, so it is always safe to call from a
    /// hook handler that may fire more than once, or race a concurrent
    /// reconciler.
    pub fn complete_pane_parked_execution(
        &self,
        execution_id: &str,
        run_status: &str,
        result_summary: Option<&str>,
    ) -> Result<Option<WorkExecution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            return Ok(None);
        }

        let now = now_string();
        let normalized_summary = normalize_optional_text(result_summary.map(str::to_owned));
        tx.execute(
            "UPDATE work_runs
             SET status = ?2,
                 result_summary = COALESCE(?3, result_summary),
                 finished_at = COALESCE(finished_at, ?4)
             WHERE execution_id = ?1
               AND finished_at IS NULL",
            params![execution_id, run_status, normalized_summary, now],
        )?;
        tx.execute(
            "UPDATE work_executions
             SET status = 'completed',
                 finished_at = ?2
             WHERE id = ?1",
            params![execution_id, now],
        )?;

        let updated = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let mut pending = PendingEvents::new();
        stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(updated))
    }

    /// Mirror a live worker's own awaiting-input signal onto its stored
    /// status: `running` → `waiting_human` when `awaiting` is true, and
    /// `waiting_human` → `running` when it is false.
    ///
    /// This is the ONLY writer of `waiting_human` for a pane-hosted worker,
    /// and the only clearer of it — called from `awaiting_input_status`'s
    /// two producers (the hook-dispatch mirror and the stalled-spawn sweep
    /// mirror), or the declaration backstop when unanswered asks park a run
    /// for human direction without releasing its pane or lease. The
    /// signal driving it — the driver's own awaiting-input notification,
    /// surfaced as [`boss_protocol::WorkerActivity::WaitingForInput`] — is
    /// the pane's positive evidence that a worker is blocked on a human,
    /// not an inference from tool-call timing.
    ///
    /// Deliberately narrow, and expressed as a status-guarded `UPDATE` so
    /// the guard is applied by the same statement that writes:
    ///
    /// - Only the `running` ⇄ `waiting_human` pair is ever touched. A
    ///   terminal row, a `waiting_review`/`waiting_merge` row, or a row
    ///   still pre-dispatch (`queued`/`ready`/`waiting_dependency`) is left
    ///   exactly as it is — those states are owned by the completion and
    ///   dispatch paths, and a late/duplicate hook must never drag one back
    ///   into a live status.
    /// - Idempotent: re-asserting the state the row is already in matches no
    ///   rows and returns `Ok(None)`, so a repeated `Notification` (or a
    ///   `Stop` that merely re-affirms a pending one) writes nothing.
    ///
    /// Returns `Ok(Some(execution))` with the post-write row when the
    /// transition actually fired, `Ok(None)` when it was a no-op.
    pub fn set_execution_awaiting_human(&self, execution_id: &str, awaiting: bool) -> Result<Option<WorkExecution>> {
        let (from, to) = if awaiting {
            (ExecutionStatus::Running, ExecutionStatus::WaitingHuman)
        } else {
            (ExecutionStatus::WaitingHuman, ExecutionStatus::Running)
        };
        let conn = self.connect()?;
        let rows_changed = conn.execute(
            "UPDATE work_executions
             SET status = ?2
             WHERE id = ?1
               AND status = ?3",
            params![execution_id, to.as_str(), from.as_str()],
        )?;
        if rows_changed == 0 {
            return Ok(None);
        }
        Ok(Some(
            query_execution(&conn, execution_id).require("execution", execution_id)?,
        ))
    }

    /// Unconditionally drive a pane-parked execution (`running` or
    /// `waiting_human`) to the `failed` terminal status and release its cube
    /// lease + workspace.
    ///
    /// For a driver that reported its own terminal turn boundary as an
    /// unrecoverable error (Codex's `task_complete.error`, or a stdout
    /// `turn.failed` / fatal `error` envelope) — the process already exited
    /// on its own, so there is nothing left to nudge or wait on. Unlike
    /// [`Self::mark_execution_orphaned`] (which deliberately keeps the lease
    /// so a still-possibly-alive worker's in-flight commits aren't
    /// abandoned), this is for a worker the driver has already told us is
    /// definitively done: releasing the lease here is correct, not
    /// premature.
    ///
    /// `error_text` becomes the terminal `work_runs.error_text` /
    /// `result_summary` so the run history carries the provider's own
    /// diagnostic, not just "failed".
    ///
    /// Idempotent: returns `Ok(None)` without writing anything if the
    /// execution is already terminal, mirroring
    /// [`Self::complete_pane_parked_execution`].
    pub fn fail_pane_parked_execution(&self, execution_id: &str, error_text: &str) -> Result<Option<WorkExecution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if existing.status.is_terminal() {
            return Ok(None);
        }

        let now = now_string();
        let normalized_error = normalize_optional_text(Some(error_text.to_owned()))
            .unwrap_or_else(|| "driver reported fatal error".to_owned());
        tx.execute(
            "UPDATE work_runs
             SET status = 'failed',
                 error_text = COALESCE(NULLIF(TRIM(error_text), ''), ?2),
                 result_summary = COALESCE(NULLIF(TRIM(result_summary), ''), ?2),
                 finished_at = COALESCE(finished_at, ?3)
             WHERE execution_id = ?1
               AND finished_at IS NULL",
            params![execution_id, normalized_error, now],
        )?;
        // Keep the diagnostic and failed status on the latest run even when it was already closed.
        tx.execute(
            "UPDATE work_runs
             SET status = 'failed',
                 error_text = COALESCE(NULLIF(TRIM(error_text), ''), ?2),
                 finished_at = COALESCE(finished_at, ?3)
             WHERE id = (
                 SELECT id FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1
             )",
            params![execution_id, normalized_error, now],
        )?;
        tx.execute(
            "UPDATE work_executions
             SET status = 'failed',
                 finished_at = COALESCE(finished_at, ?2),
                 last_error = COALESCE(NULLIF(TRIM(last_error), ''), ?3)
             WHERE id = ?1",
            params![execution_id, now, normalized_error],
        )?;

        let updated = query_execution(&tx, execution_id).require("execution", execution_id)?;
        // Canonical terminalization trace — see `mark_execution_orphaned`.
        tracing::warn!(
            execution_id = %execution_id,
            work_item_id = %updated.work_item_id,
            from_status = %existing.status,
            to_status = %updated.status,
            reason = %error_text,
            "execution terminalized: driver-reported fatal error",
        );
        crate::finding_confirmation::raise_engine_decision_in_tx(
            &tx,
            execution_id,
            "engine:finding_confirmation",
            None,
        )?;
        let mut pending = PendingEvents::new();
        stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(updated))
    }
}

/// Cancel within a caller's transaction, staging terminal events for publication after commit.
/// Unattributed: columns stay NULL and no decision-audit record is staged.
pub(crate) fn cancel_execution_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    execution_id: &str,
    opts: CancelExecutionOpts,
) -> Result<WorkExecution> {
    cancel_execution_in_tx_with_provenance(tx, pending, execution_id, opts, None, &DecisionAuditContext::default()).map(|(execution, _)| execution)
}

/// Cancel within a caller's transaction. When `provenance` is `Some`, the
/// same `UPDATE` stamps `cancel_source` / `cancel_actor` / `cancel_reason`
/// and stages a decision-terminal audit; when `None`, those columns stay
/// NULL so existing callers keep compiling until they migrate.
pub(crate) fn cancel_execution_in_tx_with_provenance(
    tx: &Connection,
    pending: &mut PendingEvents,
    execution_id: &str,
    opts: CancelExecutionOpts,
    provenance: Option<&boss_protocol::CancelProvenance>,
    context: &DecisionAuditContext,
) -> Result<(WorkExecution, bool)> {
    let existing = query_execution(tx, execution_id).require("execution", execution_id)?;
    if existing.status.is_terminal() {
        bail!(
            "execution {execution_id} is already in terminal status `{}` and cannot be cancelled",
            existing.status
        );
    }
    if opts.queued_only && !existing.status.is_pre_run() {
        if existing.status.is_live() {
            bail!(
                "execution {execution_id} is `{}` (already started); \
                     use `bossctl agents stop {execution_id}` to stop a live worker — \
                     `executions cancel` only accepts never-started \
                     (queued/ready/waiting_dependency/claimed) rows",
                existing.status
            );
        }
        bail!(
            "execution {execution_id} is `{}` and has already left the \
                 never-started set (queued/ready/waiting_dependency/claimed); \
                 use `bossctl work cancel {execution_id}` for any non-terminal \
                 row, or `bossctl agents stop` if a live worker still backs it",
            existing.status
        );
    }
    let supplied_reason = normalize_optional_text(opts.reason);
    let persist_last_error = existing.status.is_pre_run() && opts.record_failure_reason && supplied_reason.is_some();
    let reason = provenance
        .map(|p| p.reason.clone())
        .or_else(|| supplied_reason.clone())
        .unwrap_or_else(|| "explicit cancel".to_owned());
    let now = now_string();
    tx.execute(
        "UPDATE work_executions
             SET status = 'cancelled',
                 finished_at = ?2,
                last_error = CASE WHEN ?3 THEN ?4 ELSE last_error END,
                cancel_source = ?5,
                cancel_actor = ?6,
                cancel_reason = ?7
            WHERE id = ?1",
        params![
            execution_id,
            now.as_str(),
            persist_last_error,
            supplied_reason.as_deref().unwrap_or(""),
            provenance.map(|p| p.source.as_str()),
            provenance.map(|p| p.actor.as_str()),
            reason.as_str(),
        ],
    )?;
    // Live cancel only: demote active → todo when this execution is
    // still the work item's latest, and preserve the cancel reason on the
    // latest run row without touching `work_executions.last_error` (which
    // benign cancels keep unset). Never-started cancels leave the kanban
    // alone (shared helper with cancel_running_execution_and_demote_task).
    if existing.status.is_live() {
        tx.execute(
            "UPDATE work_runs
             SET error_text = COALESCE(NULLIF(TRIM(error_text), ''), ?2)
             WHERE id = (
                 SELECT id FROM work_runs
                 WHERE execution_id = ?1
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1
             )",
            params![execution_id, reason.as_str()],
        )?;
        demote_active_if_latest_execution(tx, &existing.work_item_id, execution_id, &now)?;
    }
    // Cancel means stop until asked: when this was the row's governing
    // execution, park the row on the halt surface so the board shows the
    // stop and its reason instead of a `todo`/`autostart` phantom "Queued"
    // card that nothing will ever dispatch. Guarded on latest-execution
    // and no-other-live-execution inside the helper, so cancelling a stale
    // duplicate never yanks a row a live worker still owns.
    let work_item_parked = if opts.keep_work_item_schedulable {
        false
    } else {
        park_work_item_after_cancel(
            tx,
            &existing.work_item_id,
            execution_id,
            Some(opts.actor),
            &reason,
            &now,
        )?
    };
    let updated = query_execution(tx, execution_id)?
        .with_context(|| format!("unknown execution after cancel: {execution_id}"))?;
    // Canonical terminalization trace — see `mark_execution_orphaned` for
    // why every terminal-transition site emits this line: a recurrence
    // of the ack-timeout / stale-reap contradiction (a live worker whose
    // execution the engine already terminalized) must be attributable
    // regardless of which site actually fired.
    //
    // `reason` is the operator- or engine-supplied cancel reason so the
    // audit trail distinguishes deliberate cancellation from
    // `orphaned` (engine lost the run) and `abandoned`.
    stage_cancel_provenance(
        tx,
        pending,
        CancelProvenance {
            execution_id,
            work_item_id: &updated.work_item_id,
            from_status: existing.status.clone(),
            actor: opts.actor,
            reason: &reason,
            work_item_moved: work_item_parked,
            queued_only: opts.queued_only,
            peer_pid: opts.peer_pid,
            caller_records_timeline: opts.caller_records_timeline,
        },
    )?;
    if let Some(provenance) = provenance {
        tracing::warn!(
            execution_id = %execution_id,
            work_item_id = %updated.work_item_id,
            from_status = %existing.status,
            to_status = %updated.status,
            source = %provenance.source,
            actor = %provenance.actor,
            reason = %provenance.reason,
            queued_only = opts.queued_only,
            "execution terminalized: cancel",
        );
        stage_decision_terminal(
            pending,
            tx,
            &DoomedExecution::new(execution_id, &updated.work_item_id, existing.status.as_str()),
            &ExecutionStatus::Cancelled,
            provenance,
            &DecisionAuditContext {
                queued_only: Some(opts.queued_only),
                ..context.clone()
            },
        )?;
    } else {
        tracing::warn!(
            execution_id = %execution_id,
            work_item_id = %updated.work_item_id,
            from_status = %existing.status,
            to_status = %updated.status,
            reason = %reason,
            queued_only = opts.queued_only,
            "execution terminalized: cancel",
        );
        stage_execution_terminal(pending, tx, execution_id, &updated.work_item_id)?;
    }
    Ok((updated, work_item_parked))
}

/// Reconcile the execution rows of `tasks` (one product's rows, or the rows an
/// item-level reconcile needs): mint, promote or demote each task's execution
/// exactly as an ordinary board invalidation would. Shared by
/// [`WorkDb::reconcile_product_executions`] and
/// [`WorkDb::reconcile_item_execution`].
pub(crate) fn reconcile_tasks(
    tx: &Connection,
    pending: &mut PendingEvents,
    result: &mut ExecutionReconcileResult,
    tasks: Vec<Task>,
    admission_limit: Option<usize>,
) -> Result<()> {
    // Per-row repo resolution lives inside
    // `reconcile_work_item_execution` now — the product default
    // is one of several fallbacks the resolver applies, not the
    // sole signal threaded through here.

    // Bucket the product's project-bound tasks by parent. Both
    // `kind = 'design'` and `kind = 'project_task'` share the
    // same first-incomplete-is-`ready` chain — design tasks live
    // at `ordinal = 0` so they sort to the head of the list and
    // dispatch first. The execution kind diverges per-row:
    // design dispatches as `project_design`, project_tasks as
    // `task_implementation`. This is the single point where the
    // project_design lifecycle plugs into the existing per-task
    // dispatch machinery; once routed the rest of the lifecycle
    // (PR detection, in_review→done, dependency cascade) is the
    // unchanged task path.
    let mut project_tasks: HashMap<String, Vec<Task>> = HashMap::new();
    let mut blocked_pr_roots: Vec<String> = Vec::new();
    for task in tasks {
        if task.kind != TaskKind::Revision
            && task.deleted_at.is_none()
            && task.status == TaskStatus::Blocked
            && task.pr_url.as_deref().is_some_and(|u| !u.trim().is_empty())
        {
            blocked_pr_roots.push(task.id.clone());
        }
        match task.kind {
            TaskKind::Chore | TaskKind::Followup => {
                if task_accepts_execution(&task) {
                    reconcile_work_item_execution_with_limit(
                        tx,
                        result,
                        &task.id,
                        ExecutionKind::ChoreImplementation,
                        ExecutionStatus::Ready,
                        admission_limit,
                    )?;
                }
            }
            // Investigation tasks dispatch independently (no project
            // dependency chain) — each produces one standalone doc PR.
            TaskKind::Investigation => {
                if task_accepts_execution(&task) {
                    reconcile_work_item_execution_with_limit(
                        tx,
                        result,
                        &task.id,
                        ExecutionKind::InvestigationImplementation,
                        ExecutionStatus::Ready,
                        admission_limit,
                    )?;
                }
            }
            // Design postmortems dispatch independently too — they are
            // scheduled by `project_postmortem_sweep` only once the
            // project's ordinal-based task chain is fully drained, so
            // there is never a chain to serialize against.
            TaskKind::DesignPostmortem => {
                if task_accepts_execution(&task) {
                    reconcile_work_item_execution_with_limit(
                        tx,
                        result,
                        &task.id,
                        ExecutionKind::ProjectDesign,
                        ExecutionStatus::Ready,
                        admission_limit,
                    )?;
                }
            }
            // Revision tasks dispatch independently like investigations.
            // Each pushes a new commit to the *parent's* existing PR
            // branch rather than opening a new PR.  The gate checks
            // the chain root's status first (cached): if the parent PR
            // has already merged (chain root is `done`), the revision
            // is auto-blocked here rather than dispatched.
            TaskKind::Revision => {
                if task_accepts_execution(&task) {
                    reconcile_revision_execution_with_limit(pending, tx, result, &task, admission_limit)?;
                }
            }
            TaskKind::ProjectTask | TaskKind::Design => {
                if let Some(project_id) = &task.project_id {
                    project_tasks.entry(project_id.clone()).or_default().push(task);
                }
            }
            TaskKind::Task => {
                // Plain task: no standalone execution; must be in a project.
            }
        }
    }

    for tasks in project_tasks.values_mut() {
        tasks.sort_by(|left, right| {
            left.ordinal
                .unwrap_or(i64::MAX)
                .cmp(&right.ordinal.unwrap_or(i64::MAX))
                .then_with(|| left.created_at.cmp(&right.created_at))
                .then_with(|| left.id.cmp(&right.id))
        });

        // Ordinal-chain readiness: only the single lowest-ordinal
        // incomplete task in a project is `ready`; every other project
        // task is forced to `waiting_dependency`. The declared `blocks`
        // prerequisite graph is NOT consulted here — that gate lives in
        // `reconcile_work_item_execution` (and the dispatcher). The two
        // rules disagree: a later-ordinal task with an empty prerequisite
        // list is still flipped to `waiting_dependency` by this loop.
        // That disagreement is what made the ready-window race reachable
        // (the scheduler had already picked the row up as `ready`). The
        // `claimed` status + CAS write close the race; aligning this
        // rule with the prerequisite graph is a separate change.
        //
        // The chain decides which task the engine starts next. It does not
        // hold a task that is already `active`: that task has been started,
        // by a move to Doing or by an earlier run. The explicit-start path
        // mints its execution `ready` regardless of ordinal and reconciles
        // the product in the same request, before the scheduler claims it.
        // Demoting that row would move it to `waiting_dependency`, which no
        // scheduler pass reads. The prerequisite gate in
        // `reconcile_work_item_execution` still applies to an active task.
        let first_incomplete = tasks.iter().position(task_accepts_execution);

        for (index, task) in tasks.iter().enumerate() {
            if !task_accepts_execution(task) {
                continue;
            }
            let desired_status = if Some(index) == first_incomplete || task.status == TaskStatus::Active {
                ExecutionStatus::Ready
            } else {
                ExecutionStatus::WaitingDependency
            };
            let execution_kind = match task.kind {
                TaskKind::Design => ExecutionKind::ProjectDesign,
                // Never actually reached: DesignPostmortem rows are
                // routed to the independent-dispatch arm above and never
                // land in `project_tasks`. Mapped defensively in case
                // that invariant ever breaks.
                TaskKind::DesignPostmortem => ExecutionKind::ProjectDesign,
                // All remaining kinds in this bucket are project_task rows;
                // the other variants are handled before being bucketed here.
                TaskKind::ProjectTask
                | TaskKind::Chore
                | TaskKind::Followup
                | TaskKind::Investigation
                | TaskKind::Revision
                | TaskKind::Task => ExecutionKind::TaskImplementation,
            };
            reconcile_work_item_execution_with_limit(
                tx,
                result,
                &task.id,
                execution_kind,
                desired_status,
                admission_limit,
            )?;
        }
    }

    for root_id in blocked_pr_roots {
        let _ = crate::parent_revision_reconcile::reconcile_parent_in_review_for_active_revision_in_tx(
            pending,
            tx,
            &root_id,
            "engine",
            "reconcile_tasks",
            crate::parent_revision_reconcile::ParentRevisionReconcileMode::Passive,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod event_bus_tests;

#[cfg(test)]
mod cancel_provenance_tests {
    use super::*;

    #[test]
    fn actor_prose_uses_the_status_actor_vocabulary() {
        assert_eq!(describe_cancel_actor(Some(StatusActor::Human)), "a human");
        assert_eq!(describe_cancel_actor(Some(StatusActor::Boss)), "the coordinator");
        assert_eq!(describe_cancel_actor(Some(StatusActor::Engine)), "the engine");
        assert_eq!(describe_cancel_actor(None), "a party the engine did not record");
        assert_eq!(CancelExecutionOpts::default().actor, StatusActor::Engine);
    }
}
