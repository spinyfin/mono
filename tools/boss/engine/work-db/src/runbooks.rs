//! Transactional runbook persistence. Callers must supply already-redacted text.
use super::*;
pub use boss_engine_storage_values::runbook::*;

pub(crate) fn require_enabled(conn: &Connection) -> Result<()> {
    anyhow::ensure!(crate::flags::enabled(conn)?, "runbook surface is disabled");
    Ok(())
}

pub(crate) fn require_run(conn: &Connection, run: &str) -> Result<Task> {
    require_enabled(conn)?;
    let task_id: String = conn.query_row("SELECT work_item_id FROM runbook_runs WHERE id = ?1", [run], |r| {
        r.get(0)
    })?;
    let task = query_task(conn, &task_id)?.context("runbook task is missing")?;
    anyhow::ensure!(
        task.human_driven && task.deleted_at.is_none() && task.status != TaskStatus::Archived,
        "runbook requires a live human-driven task"
    );
    Ok(task)
}

pub(crate) fn steps(conn: &Connection, run: &str) -> Result<Vec<RunbookStepState>> {
    let mut stmt = conn.prepare(
        "SELECT step_id, state, check_kind, check_fingerprint_sha256, check_stale, active,
            last_checked_at, satisfied_at, regressed_at, evidence_summary, evidence_detail_json,
            failure_reason, claimed_by, claimed_at, claim_note, handback_json, pending_proposal_json
         FROM runbook_step_states WHERE run_id = ?1 ORDER BY ordinal, step_id",
    )?;
    Ok(stmt
        .query_map([run], |row| {
            let state: String = row.get(1)?;
            let decode_error =
                |e| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e));
            let detail: Option<String> = row.get(10)?;
            let actor: Option<String> = row.get(12)?;
            Ok(RunbookStepState {
                step_id: row.get(0)?,
                state: serde_json::from_value(serde_json::Value::String(state)).map_err(decode_error)?,
                check_kind: row.get(2)?,
                check_fingerprint_sha256: row.get(3)?,
                check_stale: row.get(4)?,
                active: row.get(5)?,
                last_checked_at: row.get(6)?,
                satisfied_at: row.get(7)?,
                regressed_at: row.get(8)?,
                evidence_summary: row.get(9)?,
                evidence_detail: detail
                    .map(|s| serde_json::from_str(&s))
                    .transpose()
                    .map_err(decode_error)?,
                failure_reason: row.get(11)?,
                claim: match actor {
                    Some(actor) => Some(StepClaim {
                        actor,
                        at: row.get(13)?,
                        note: row.get(14)?,
                    }),
                    None => None,
                },
                handback_json: row.get(15)?,
                pending_proposal_json: row.get(16)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn active_step(conn: &Connection, run: &str, step: &str) -> Result<RunbookStepState> {
    steps(conn, run)?
        .into_iter()
        .find(|s| s.step_id == step && s.active)
        .context("unknown or retired runbook step")
}

pub(crate) fn event(conn: &Connection, run: &str, step: &str, kind: &str, actor: &str, summary: &str) -> Result<()> {
    event_with_proposal(
        conn,
        run,
        step,
        kind,
        actor,
        summary,
        EventProposal {
            sha256: None,
            pending_proposal: None,
            attempt_id: None,
        },
    )
}

/// Proposal identity captured for an audit event, including the payload that
/// an update is about to clear from the step row.
pub(crate) struct EventProposal<'a> {
    pub sha256: Option<&'a str>,
    pub pending_proposal: Option<&'a str>,
    pub attempt_id: Option<&'a str>,
}

/// Records an audit event, optionally binding the approved proposal and
/// overriding the detail snapshot's pending proposal when the update cleared it.
pub(crate) fn event_with_proposal(
    conn: &Connection,
    run: &str,
    step: &str,
    kind: &str,
    actor: &str,
    summary: &str,
    proposal: EventProposal<'_>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO runbook_step_events(id, run_id, step_id, event_kind, actor, proposal_sha256,
            summary, created_at, detail_json)
        SELECT ?1, ?2, ?3, ?4, ?5, ?8, ?6, ?7, json_object(
            'state', state, 'check_fingerprint_sha256', check_fingerprint_sha256,
            'act_fingerprint_sha256', act_fingerprint_sha256,
            'definition_sha256', (SELECT definition_sha256 FROM runbook_runs WHERE id = ?2),
            'check_stale', check_stale, 'evidence_detail', json(evidence_detail_json),
            'pending_proposal', json(COALESCE(?9, pending_proposal_json)),
            'handback', json(handback_json), 'attempt_id', ?10)
        FROM runbook_step_states WHERE run_id = ?2 AND step_id = ?3",
        params![
            next_id("rbe"),
            run,
            step,
            kind,
            actor,
            summary,
            now_string(),
            proposal.sha256,
            proposal.pending_proposal,
            proposal.attempt_id
        ],
    )?;
    Ok(())
}

/// Recompute only waiting states; never demote verified observations because an
/// earlier step is not yet true. Stale checks cannot satisfy dependency edges.
pub(crate) fn refresh_ready(conn: &Connection, run: &str) -> Result<()> {
    conn.execute(
        "UPDATE runbook_step_states AS s SET state = CASE WHEN EXISTS (
            SELECT 1 FROM json_each(s.after_json) dep
            LEFT JOIN runbook_step_states p ON p.run_id = s.run_id AND p.step_id = dep.value AND p.active = 1
            WHERE p.step_id IS NULL OR p.check_stale = 1 OR p.state NOT IN ('CHECKED', 'UNVERIFIABLE_DONE')
        ) THEN 'BLOCKED' ELSE 'READY' END
        WHERE s.run_id = ?1 AND s.active = 1 AND s.state IN ('READY', 'BLOCKED')",
        [run],
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn get_runbook(&self, task_id: &str) -> Result<Option<RunbookRun>> {
        let conn = self.connect()?;
        require_enabled(&conn)?;
        let run = conn
            .query_row(
                "SELECT id, work_item_id, source_kind, source_path, definition_sha256, created_at, updated_at
             FROM runbook_runs WHERE work_item_id = ?1 AND target_key = ''",
                [task_id],
                |r| {
                    Ok(RunbookRun {
                        id: r.get(0)?,
                        work_item_id: r.get(1)?,
                        source_kind: r.get(2)?,
                        source_path: r.get(3)?,
                        definition_sha256: r.get(4)?,
                        created_at: r.get(5)?,
                        updated_at: r.get(6)?,
                        steps: Vec::new(),
                    })
                },
            )
            .optional()?;
        run.map(|mut run| {
            require_run(&conn, &run.id)?;
            run.steps = steps(&conn, &run.id)?;
            Ok(run)
        })
        .transpose()
    }

    pub(crate) fn runbook_step_events(&self, run: &str) -> Result<Vec<RunbookStepEvent>> {
        let conn = self.connect()?;
        require_run(&conn, run)?;
        let mut stmt = conn.prepare(
            "SELECT id, step_id, event_kind, actor, summary, detail_json, created_at
            FROM runbook_step_events WHERE run_id = ?1 ORDER BY created_at, rowid",
        )?;
        Ok(stmt
            .query_map([run], |r| {
                Ok(RunbookStepEvent {
                    id: r.get(0)?,
                    step_id: r.get(1)?,
                    event_kind: r.get(2)?,
                    actor: r.get(3)?,
                    summary: r.get(4)?,
                    detail_json: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// An action's claim never changes verified state, evidence or satisfaction.
    pub fn record_runbook_claim(&self, run: &str, step: &str, claim: &StepClaim) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = require_run(&tx, run)?;
        active_step(&tx, run, step)?;
        tx.execute(
            "UPDATE runbook_step_states SET claimed_by = ?3, claimed_at = ?4, claim_note = ?5,
            updated_at = ?6 WHERE run_id = ?1 AND step_id = ?2",
            params![run, step, claim.actor, claim.at, claim.note, now_string()],
        )?;
        event(&tx, run, step, "claim", &claim.actor, &claim.note)?;
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Only check evaluators call this API; RPC owner claims use the separate path.
    /// Reject results whose definition changed while the check was in flight.
    pub fn record_runbook_check(&self, run: &str, step: &str, result: &RunbookCheckResult) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = require_run(&tx, run)?;
        let previous = active_step(&tx, run, step)?;
        anyhow::ensure!(previous.check_kind != "none", "uncheckable steps cannot become CHECKED");
        anyhow::ensure!(
            previous.check_fingerprint_sha256 == result.check_fingerprint_sha256,
            "check definition changed while evaluation was running"
        );
        let in_flight = matches!(previous.state, StepState::AwaitingApproval | StepState::AgentRunning);
        let preserve_in_flight = result.outcome != CheckOutcome::Pass
            && (result.reason != CheckReason::PostAction || result.outcome == CheckOutcome::InProgress)
            && in_flight;
        let state = if preserve_in_flight {
            match previous.state {
                StepState::AwaitingApproval => "AWAITING_APPROVAL",
                _ => "AGENT_RUNNING",
            }
        } else if previous.state == StepState::Checking
            && result.reason == CheckReason::Passive
            && result.outcome != CheckOutcome::Pass
        {
            "CHECKING"
        } else {
            match result.outcome {
                CheckOutcome::Pass => "CHECKED",
                CheckOutcome::InProgress if previous.state == StepState::Checked => "CHECKED",
                CheckOutcome::InProgress => "READY",
                _ if previous.satisfied_at.is_some() => "REGRESSED",
                CheckOutcome::NotYetPresent
                    if result.reason == CheckReason::Passive
                        && previous.claim.is_none()
                        && !matches!(previous.state, StepState::Failed | StepState::AgentRunning) =>
                {
                    "READY"
                }
                _ => "FAILED",
            }
        };
        let already_checked = previous.state == StepState::Checked;
        let old_build = previous
            .evidence_detail
            .as_ref()
            .and_then(|detail| detail.verified_build.as_ref());
        let new_build = result.detail.as_ref().and_then(|detail| detail.verified_build.as_ref());
        let replacement_release =
            already_checked && matches!((old_build, new_build), (Some(old), Some(new)) if old != new);
        let update_satisfied_at = state == "CHECKED" && (!already_checked || replacement_release);
        let clear_stale = result.outcome != CheckOutcome::InProgress;
        let now = now_string();
        tx.execute(
            "UPDATE runbook_step_states SET state = ?3,
            check_stale = CASE WHEN ?9 THEN 0 ELSE check_stale END, last_checked_at = ?4,
            satisfied_at = CASE WHEN ?7 THEN ?4 ELSE satisfied_at END,
            regressed_at = CASE WHEN ?3 = 'REGRESSED' THEN COALESCE(regressed_at, ?4) ELSE NULL END,
            evidence_summary = ?5, evidence_detail_json = COALESCE(?6, evidence_detail_json),
            failure_reason = CASE WHEN ?3 IN ('FAILED', 'REGRESSED') THEN ?5 ELSE NULL END,
            pending_proposal_json = CASE WHEN ?8 THEN pending_proposal_json ELSE NULL END,
            updated_at = ?4 WHERE run_id = ?1 AND step_id = ?2",
            params![
                run,
                step,
                state,
                now,
                result.summary,
                result.detail.as_ref().map(serde_json::to_string).transpose()?,
                update_satisfied_at,
                preserve_in_flight,
                clear_stale
            ],
        )?;
        event(&tx, run, step, state, "check", &result.summary)?;
        self.finish_runbook_write(&tx, run)?;
        let mut pending = PendingEvents::new();
        self.complete_verified_runbook(&tx, &mut pending, run, &task, false)?;
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Operator authorization belongs at the RPC boundary. Checkable steps cannot
    /// be marked or unmarked manually, even if they have never passed a check.
    #[cfg(test)]
    pub(crate) fn mark_unverifiable_step_done(&self, run: &str, step: &str, done: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = require_run(&tx, run)?;
        let previous = active_step(&tx, run, step)?;
        anyhow::ensure!(
            previous.check_kind == "none",
            "only check=none steps support owner confirmation or undo"
        );
        if done {
            anyhow::ensure!(
                previous.state == StepState::Ready,
                "only a ready step can be marked done"
            );
        } else {
            anyhow::ensure!(
                previous.state == StepState::UnverifiableDone,
                "only an owner-confirmed step can be undone"
            );
        }
        let state = if done { "UNVERIFIABLE_DONE" } else { "READY" };
        tx.execute(
            "UPDATE runbook_step_states SET state = ?3, check_stale = 0, updated_at = ?4
            WHERE run_id = ?1 AND step_id = ?2",
            params![run, step, state, now_string()],
        )?;
        event(
            &tx,
            run,
            step,
            if done { "owner_done" } else { "owner_undo" },
            "human",
            state,
        )?;
        self.finish_runbook_write(&tx, run)?;
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// One-click completion for runs containing owner-confirmed uncheckable steps.
    #[cfg(test)]
    pub(crate) fn complete_owner_confirmed_runbook(&self, run: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = require_run(&tx, run)?;
        let mut pending = PendingEvents::new();
        anyhow::ensure!(
            self.complete_verified_runbook(&tx, &mut pending, run, &task, true)?,
            "runbook is not ready for completion"
        );
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}

impl WorkDb {
    pub(crate) fn finish_runbook_write(&self, tx: &Connection, run: &str) -> Result<()> {
        refresh_ready(tx, run)?;
        tx.execute(
            "UPDATE runbook_runs SET updated_at = ?2 WHERE id = ?1",
            params![run, now_string()],
        )?;
        Ok(())
    }

    pub(crate) fn complete_verified_runbook(
        &self,
        tx: &rusqlite::Transaction<'_>,
        pending: &mut PendingEvents,
        run: &str,
        task: &Task,
        owner: bool,
    ) -> Result<bool> {
        require_enabled(tx)?;
        let steps = steps(tx, run)?;
        let active: Vec<_> = steps.iter().filter(|s| s.active).collect();
        if active.is_empty()
            || task.status.is_terminal()
            || parking::is_parked(tx, &task.id)?
            || !deps::gating_prereqs_for(tx, &task.id)?.is_empty()
            || active.iter().any(|s| {
                s.check_stale
                    || !(s.state == StepState::Checked
                        || (owner && s.state == StepState::UnverifiableDone && s.check_kind == "none"))
            })
        {
            return Ok(false);
        }
        self.update_task_in_tx(
            tx,
            pending,
            &task.id,
            WorkItemPatch::builder()
                .status("done")
                .completion_summary(if owner {
                    "Runbook completed with owner-confirmed uncheckable steps."
                } else {
                    "Every applicable runbook step was checked and verified."
                })
                .build(),
            crate::task_status_audit::WriteAttribution {
                actor: if owner { "human" } else { "engine" },
                provenance: Some("runbook_completion"),
            },
        )?;
        Ok(true)
    }
}
