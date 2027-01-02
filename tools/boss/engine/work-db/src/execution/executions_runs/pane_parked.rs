//! Transitions for pane-parked executions (`running` / `waiting_human`) whose
//! spawn `work_runs` row has already closed.

use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Human-actionable questions for this execution (matching `execution_id`
    /// when set, and falling back to the work item when `execution_id` is
    /// null), including a link to a canonical question. Gatekeeper-pending
    /// questions are still engine work.
    pub fn execution_has_open_operator_question(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let direct: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM operator_questions q
             JOIN work_executions e ON e.work_item_id = q.work_item_id
             WHERE e.id = ?1
               AND q.status = 'open'
               AND (q.execution_id = e.id OR q.execution_id IS NULL))",
            [execution_id],
            |row| row.get(0),
        )?;
        Ok(direct || crate::question_dedup::open_linked_question_text_for_execution(&conn, execution_id)?.is_some())
    }

    /// Unconditionally drive a pane-parked execution (`running` or
    /// `waiting_human`) to the `completed` terminal status, for a Stop-hook
    /// finalizer whose worker's real decision (a triage marker, an
    /// answer-agent reply) is resolved well after the pane's *spawn* already
    /// completed.
    ///
    /// Closes open runs and transitions the execution in one transaction.
    /// It also accepts legacy executions whose run was closed at spawn.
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
        self.complete_pane_parked_execution_with_source(execution_id, run_status, result_summary, None)
    }

    /// Like [`Self::complete_pane_parked_execution`], recording which engine
    /// completion path finalized the execution in the same transaction.
    pub fn complete_pane_parked_execution_with_source(
        &self,
        execution_id: &str,
        run_status: &str,
        result_summary: Option<&str>,
        completion_source: Option<&str>,
    ) -> Result<Option<WorkExecution>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            return Ok(None);
        }

        let now = now_string();
        let normalized_summary = normalize_optional_text(result_summary.map(str::to_owned));
        let normalized_completion_source = normalize_optional_text(completion_source.map(str::to_owned));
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
                 finished_at = ?2,
                 completion_source = COALESCE(?3, completion_source)
             WHERE id = ?1",
            params![execution_id, now, normalized_completion_source.as_deref()],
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
        crate::question_lookup::park_if_terminal_execution_left_question_in_tx(
            &tx,
            &mut pending,
            execution_id,
            &updated.work_item_id,
            &now,
            "terminal_execution_with",
        )?;
        stage_execution_terminal(&mut pending, &tx, execution_id, &updated.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(updated))
    }
}
