//! Split out of `completion.rs`. Inherent methods on
//! [`WorkerCompletionHandler`]. Structural move only — no behavioural
//! change; see [`super`] for the handler struct, shared types, traits,
//! and free helpers this module reaches via `use super::*`.

use super::*;

impl WorkerCompletionHandler {
    /// Catch-all finaliser for conflict-resolution workers — the
    /// merge-conflict twin of [`Self::finalize_ci_remediation_attempt`].
    /// Fires for every Stop event on a conflict-resolution revision
    /// (`revision_implementation` whose `created_via` is `merge-conflict:*`)
    /// or a legacy `conflict_resolution` execution.
    ///
    /// **Why this exists.** Conflict resolution was unified onto the
    /// revision substrate (`unify-pr-remediation-on-revisions.md`); the
    /// fix vehicle is now a `revision_implementation` execution. When such
    /// a worker stops WITHOUT pushing — it stalled before the push step,
    /// hit a stop condition without classifying, or was nudged to
    /// exhaustion — nothing retired the bound `conflict_resolutions`
    /// ledger row. It stranded `pending` forever: the operator sees a
    /// "revision task that does nothing", and once `main` moves again the
    /// detector mints a fresh conflict revision against the new base SHA
    /// (the re-mint loop). This finaliser closes that gap: a worker that
    /// the auto-nudge breaker has parked (no push, no resume coming) marks
    /// the attempt `failed` with [`CONFLICT_NO_PUSH_REASON`], so the
    /// parent surfaces `blocked: merge_conflict` for human attention
    /// instead of looping, and the ledger is honest.
    ///
    /// **Conservatism.** Unlike the CI twin (which marks failed on the
    /// first idle Stop), this fires ONLY on a breaker park —
    /// [`StopOutcome::NudgeBreakerParked`] or the run-done backstop's
    /// [`StopOutcome::RunUndeclaredParked`], which wraps it — the genuine
    /// "no push, and the engine has stopped trying" terminal. While the worker is still
    /// being nudged (`AwaitingInput`) the attempt is left `pending` so a
    /// worker that resumes and pushes is never prematurely failed and the
    /// detector's in-flight dedup keeps holding (no duplicate revision).
    ///
    /// Idempotent — [`WorkDb::mark_conflict_resolution_failed`] WHERE-guards
    /// on `status IN ('pending', 'running')`, so a duplicate call after a
    /// terminal transition writes nothing.
    pub async fn finalize_conflict_resolution_attempt(
        &self,
        execution: &crate::work::WorkExecution,
        outcome: &StopOutcome,
    ) {
        // Only the genuine "stopped, no push, breaker gave up" terminal
        // retires the attempt. Bail early on every other outcome so we
        // never touch the ledger for a worker that pushed, is still being
        // nudged, or hit a transient probe failure.
        //
        // `RunUndeclaredParked` counts: it IS a breaker park — the run-done
        // backstop wraps `NudgeBreakerParked` to name *why* the asking
        // stopped — and a conflict revision that reaches it has stopped
        // without pushing exactly as the raw variant means. Missing it here
        // would strand the `conflict_resolutions` row `pending` forever,
        // which is the "revision tasks that do nothing" stall this
        // finalizer exists to prevent.
        if !matches!(
            outcome,
            StopOutcome::NudgeBreakerParked { .. }
                | StopOutcome::RunUndeclaredParked { .. }
                | StopOutcome::RunDoneDeclaredWithoutDelivery { .. }
        ) {
            return;
        }

        // Resolve the parent chore that owns the `conflict_resolutions`
        // row. Mirrors `try_retire_cleared_blocking_signal`: for a
        // revision the chore is `parent_task_id`, and we only act when the
        // revision is merge-conflict provenance (a `ci-fix:` revision has
        // no conflict attempt to retire).
        let parent_chore_id = match execution.kind {
            ExecutionKind::ConflictResolution => execution.work_item_id.clone(),
            ExecutionKind::RevisionImplementation => {
                let task = match self.work_db.get_work_item(&execution.work_item_id) {
                    Ok(WorkItem::Task(t)) if t.kind == TaskKind::Revision => t,
                    _ => return,
                };
                if !task.created_via.as_str().starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX) {
                    return;
                }
                match task.parent_task_id {
                    Some(parent) => parent,
                    None => return,
                }
            }
            _ => return,
        };

        let attempt = match self.work_db.active_conflict_resolution_for_work_item(&parent_chore_id) {
            Ok(Some(attempt)) => attempt,
            Ok(None) => {
                tracing::debug!(
                    execution_id = %execution.id,
                    work_item_id = %parent_chore_id,
                    "conflict-resolution finalizer: no active attempt; nothing to do",
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    work_item_id = %parent_chore_id,
                    ?err,
                    "conflict-resolution finalizer: failed to look up active attempt",
                );
                return;
            }
        };
        // Already past the "live attempt with no recorded outcome" window
        // — a push retired it `succeeded`, the worker classified it via
        // `mark-failed`, or some other path closed the row. Note that
        // revision-backed attempts stay `pending` in production
        // (`mark_conflict_resolution_running` is only used by the legacy
        // bespoke dispatch), so `pending` is a live state here, not a
        // no-op.
        if !matches!(attempt.status.as_str(), "pending" | "running")
            || attempt.head_sha_after.is_some()
            || attempt.failure_reason.is_some()
        {
            return;
        }

        if matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. })
            && !matches!(
                self.work_db.execution_run_done_outcome(&execution.id),
                Ok(Some(boss_protocol::RunDoneOutcome::Delivered))
            )
        {
            // A `blocked` declaration uses the repeated-blocker path, which
            // leaves the first occurrence pending for one retry. A
            // `delivered` declaration that could not bind a PR falls through
            // and retires the attempt, so a later AlreadyTerminal submission
            // retry cannot leave the ledger row pending.
            match self.work_db.evaluate_dead_conflict_revision(&attempt.id, None) {
                Ok(crate::work::DeadConflictRevisionVerdict::StoppedRepeatedBlocker(updated)) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        work_item_id = %parent_chore_id,
                        attempt_id = %updated.id,
                        pr_url = %updated.pr_url,
                        reason = crate::work::REPEATED_DECLARED_BLOCKER_REASON,
                        "conflict-resolution finalizer: worker declared the same blocker twice on an unchanged base; remediation stopped",
                    );
                    self.publisher
                        .publish_frontend_event_on_product(
                            &updated.product_id,
                            FrontendEvent::ConflictResolutionFailed {
                                attempt: self.work_db.remediation_entry(updated.list_entry()),
                                product_id: updated.product_id.clone(),
                                work_item_id: updated.work_item_id.clone(),
                                attempt_id: updated.id.clone(),
                                pr_url: updated.pr_url.clone(),
                                failure_reason: crate::work::REPEATED_DECLARED_BLOCKER_REASON.to_owned(),
                            },
                        )
                        .await;
                    self.publisher
                        .publish_work_item_changed(&updated.product_id, &updated.work_item_id, "blocked_merge_conflict")
                        .await;
                }
                Ok(crate::work::DeadConflictRevisionVerdict::AllowRetry) => {}
                Err(err) => {
                    tracing::warn!(
                        attempt_id = %attempt.id,
                        ?err,
                        "conflict-resolution finalizer: failed to evaluate declared blocker",
                    );
                }
            }
            return;
        }

        let updated = match self
            .work_db
            .mark_conflict_resolution_failed(&attempt.id, CONFLICT_NO_PUSH_REASON)
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                tracing::debug!(
                    attempt_id = %attempt.id,
                    "conflict-resolution finalizer: attempt already terminal between probes",
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    attempt_id = %attempt.id,
                    ?err,
                    "conflict-resolution finalizer: failed to mark attempt failed",
                );
                return;
            }
        };

        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %parent_chore_id,
            attempt_id = %updated.id,
            pr_url = %updated.pr_url,
            reason = CONFLICT_NO_PUSH_REASON,
            ?outcome,
            "conflict-resolution finalizer: worker parked without pushing; attempt marked failed",
        );

        self.publisher
            .publish_frontend_event_on_product(
                &updated.product_id,
                FrontendEvent::ConflictResolutionFailed {
                    attempt: self.work_db.remediation_entry(updated.list_entry()),
                    product_id: updated.product_id.clone(),
                    work_item_id: updated.work_item_id.clone(),
                    attempt_id: updated.id.clone(),
                    pr_url: updated.pr_url.clone(),
                    failure_reason: CONFLICT_NO_PUSH_REASON.to_owned(),
                },
            )
            .await;
    }

    /// Phase 10 #33: catch-all finaliser for `ci_remediation` workers.
    /// Mirrors [`Self::finalize_conflict_resolution_attempt`]. Fires for
    /// every Stop event on a `ci_remediation` execution; decides whether
    /// to mark the bound `ci_remediations` row `failed` with the
    /// catch-all reason ([`CI_NO_PUSH_REASON`]).
    ///
    /// Same rule as the conflict-resolver flow: if the attempt is still
    /// `running`, `head_sha_after IS NULL`, `failure_reason IS NULL`,
    /// AND the worker exited without pushing (PR not freshly bound),
    /// the engine has no signal that the worker classified its own
    /// outcome — default to `failed` with the catch-all reason. On
    /// `Fresh` / `Merged` outcomes the merge poller's `on_ci_resolved`
    /// retire path will mark the attempt `succeeded` shortly. On the
    /// `Stale` / `EmptyDiff` paths the on-Stop probe queue is already
    /// chasing the worker for a follow-up push, so leave the attempt
    /// alone.
    ///
    /// Idempotent — the underlying
    /// [`WorkDb::mark_ci_remediation_failed`] WHERE-guards on
    /// `status IN ('pending', 'running')`, so a duplicate finaliser
    /// call after a terminal transition writes nothing.
    pub async fn finalize_ci_remediation_attempt(&self, execution: &crate::work::WorkExecution, outcome: &StopOutcome) {
        let attempt = match self
            .work_db
            .active_ci_remediation_for_work_item(&execution.work_item_id)
        {
            Ok(Some(attempt)) => attempt,
            Ok(None) => {
                tracing::debug!(
                    execution_id = %execution.id,
                    work_item_id = %execution.work_item_id,
                    "ci-remediation finalizer: no active attempt; nothing to do",
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    work_item_id = %execution.work_item_id,
                    ?err,
                    "ci-remediation finalizer: failed to look up active attempt",
                );
                return;
            }
        };
        // Already past the "running with no outcome" window — the
        // worker classified via `mark-failed` / `mark-retriggered`,
        // the poller already retired it, or some other path closed
        // the row. Nothing for the catch-all to do.
        if attempt.status != "running" || attempt.head_sha_after.is_some() || attempt.failure_reason.is_some() {
            return;
        }

        let should_mark_failed = match outcome {
            // Worker pushed (or the PR is already merged from this run).
            // The merge poller's on_ci_resolved retire path will mark
            // the attempt `succeeded` once CI is green.
            StopOutcome::PrDetected { .. } | StopOutcome::PrMerged { .. } => false,
            // Worker pushed something but the PR head still trails the
            // worker's local commits, or pushed an empty diff. The
            // on-Stop probe path has already nudged the worker; don't
            // pre-empt with a `failed` mark.
            StopOutcome::StalePr { .. } | StopOutcome::EmptyDiffPr { .. } => false,
            // Race with an already-finalized execution, or a stale Stop
            // from a superseded reused-workspace occupant.
            StopOutcome::WaitingPrerequisites
            | StopOutcome::AlreadyTerminal
            | StopOutcome::UnknownExecution
            | StopOutcome::SupersededInWorkspace => false,
            // Incident-001 gates (mirrors conflict finalizer).
            StopOutcome::RunningNoStagedPr => false,
            StopOutcome::FallbackDisabledByFlag => false,
            // Breaker parked the execution for a human; don't mark the
            // attempt failed (that risks a retrigger that re-loops).
            StopOutcome::NudgeBreakerParked { .. } => false,
            StopOutcome::NudgeDebounced => false,
            // Worker declared an unresolved escalation/blocker; the
            // auto-nudge is suppressed, not the attempt marked failed —
            // mirrors NudgeBreakerParked.
            StopOutcome::EscalationPending { .. } => false,
            // Worker is narrating a legitimate backgrounded build/test wait;
            // the auto-nudge is suppressed, not the attempt marked failed —
            // mirrors EscalationPending/NudgeBreakerParked.
            StopOutcome::BuildWaitPending { .. } => false,
            // Worker's process tree still has live background children
            // (a backgrounded subagent); the auto-nudge is suppressed, not
            // the attempt marked failed — mirrors BuildWaitPending.
            StopOutcome::BackgroundChildrenPending { .. } => false,
            // The run-done gate is holding this run because it has not
            // declared itself finished. That is the opposite of a failed
            // attempt: nothing has been concluded about it yet, and marking
            // the ledger row `failed` here would retire an attempt whose
            // worker may still be mid-fix — mirrors BackgroundChildrenPending.
            StopOutcome::AwaitingRunDoneDeclaration { .. } => false,
            // The run-done backstop parked the run for a human after its ask
            // went unanswered. Same reasoning as NudgeBreakerParked (which
            // this outcome wraps): a human now owns the decision, and marking
            // the attempt failed risks a retrigger that re-loops.
            StopOutcome::RunUndeclaredParked { .. } => false,
            // An operator explicitly held this execution; nothing about
            // the CI attempt changes while held — mirrors EscalationPending.
            StopOutcome::Held { .. } => false,
            // Worker declared a time-bounded wait; the auto-nudge is
            // suppressed, not the attempt marked failed — mirrors Held.
            StopOutcome::WorkerWaitPending { .. } => false,
            // Signal was already cleared before this worker ran — the
            // attempt has been marked succeeded by try_retire_cleared_blocking_signal.
            StopOutcome::SignalAlreadyCleared { .. } => false,
            // Deliverable-satisfied gate: the bound PR was already clean
            // (CI green + no conflict) or merged when the worker stopped
            // without pushing. The execution is finalized, not failed.
            StopOutcome::DeliverableSatisfied { .. } => false,
            // Worker re-triggered a flaky/infra failure — the attempt was
            // already flipped to terminal `retriggered` by mark-retriggered,
            // so there is no running row to retire here, and this is
            // explicitly NOT a failure.
            StopOutcome::FlakyRetriggered { .. } => false,
            // Unreachable here (this finalizer only runs for `ci_remediation`
            // kind), but a triage outcome must never mark a CI attempt failed.
            StopOutcome::AutomationTriage { .. } => false,
            // Unreachable here for the same reason: an answer-agent outcome
            // must never mark a CI attempt failed either.
            StopOutcome::AnswerAgent { .. } => false,
            // Unreachable here for the same reason: a progression outcome
            // must never mark a CI attempt failed either.
            StopOutcome::Progression => false,
            // Unreachable here for the same reason: a review-guide outcome
            // must never mark a CI attempt failed either (this finalizer
            // only runs for `ci_remediation` kind).
            StopOutcome::ReviewGuide { .. } => false,
            // Unreachable: reviewer executions short-circuit before CI
            // remediation finalisation. Covered for exhaustiveness.
            StopOutcome::ReviewerEnqueued { .. }
            | StopOutcome::ReviewPassCompleted { .. }
            | StopOutcome::ReviewPassRevisionCreated { .. }
            | StopOutcome::ReviewPassAwaitingResult => false,
            // Unreachable: the no-op terminal only fires for chore/task
            // implementation kinds, never ci_remediation. A verified
            // already-done run is a success, not a failure.
            StopOutcome::NoChangesNeeded { .. } => false,
            // Catch-all branches: worker exited without evidence of a
            // push and without classifying via `mark-failed`.
            StopOutcome::AwaitingInput
            | StopOutcome::DetectorFailed
            | StopOutcome::NoWorkspace
            | StopOutcome::DbError => true,
            // The driver reported an unrecoverable error, or the engine could
            // not collect a required remote artifact — the execution has already
            // been failed. Mark the CI attempt
            // failed too rather than leaving it `running` forever; there is
            // no live worker left to retrigger or push anything.
            StopOutcome::DriverTerminalError { .. } | StopOutcome::RemoteCollectionFailed { .. } => true,
            StopOutcome::ProviderLimitRequeued { .. } => false,
            // The terminal PR-detection/nudge/park decision was withheld for
            // this boundary because a probe was just delivered — the
            // worker's turn loop is still live and will produce another
            // Stop, which re-runs this finalizer. Not a failure.
            StopOutcome::DeferredForProbeTurn => false,
            // Unreachable here: a `run_done` declaration finalizes
            // synchronously from the SubmitProposal RPC handler
            // (`app::proposals`), never from `on_stop_inner` — this
            // finalizer's `outcome` can never be this variant. Covered for
            // exhaustiveness like the other unreachable arms above.
            StopOutcome::RunDoneDeclaredWithoutDelivery { .. } => false,
            // The conflict delivery gate failed the execution because the
            // resolution was not verified; the attempt it belonged to is
            // retired as unsuccessful.
            StopOutcome::ConflictDeliveryUnverified { .. } => true,
            // The foreign-PR guard already failed the execution visibly;
            // the attempt it belonged to is retired as unsuccessful.
            StopOutcome::ForeignPrRefused { .. } => true,
            // A merged PR on a non-default base already failed the execution;
            // the attempt it belonged to is retired as unsuccessful.
            StopOutcome::MergedUnsupportedBaseRefused { .. } => true,
            // The PR base policy refusal parks the live execution for a
            // retarget; the attempt is not over.
            StopOutcome::PrBaseRefused { .. } => false,
        };
        if !should_mark_failed {
            return;
        }

        let updated = match self.work_db.mark_ci_remediation_failed(&attempt.id, CI_NO_PUSH_REASON) {
            Ok(Some(row)) => row,
            Ok(None) => {
                tracing::debug!(
                    attempt_id = %attempt.id,
                    "ci-remediation finalizer: attempt already terminal between probes",
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    attempt_id = %attempt.id,
                    ?err,
                    "ci-remediation finalizer: failed to mark attempt failed",
                );
                return;
            }
        };

        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            attempt_id = %updated.id,
            pr_url = %updated.pr_url,
            reason = CI_NO_PUSH_REASON,
            ?outcome,
            "ci-remediation finalizer: worker exited without pushing; attempt marked failed",
        );

        self.publisher
            .publish_frontend_event_on_product(
                &updated.product_id,
                FrontendEvent::CiRemediationFailed {
                    attempt: self.work_db.remediation_entry(updated.list_entry()),
                    product_id: updated.product_id.clone(),
                    work_item_id: updated.work_item_id.clone(),
                    attempt_id: updated.id.clone(),
                    pr_url: updated.pr_url.clone(),
                    failure_reason: CI_NO_PUSH_REASON.to_owned(),
                },
            )
            .await;
    }
}
