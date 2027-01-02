//! Persistence boundary for action runners; actions cannot write CHECKED.
use super::*;
use crate::runbooks::{EventProposal, active_step, event_with_proposal, require_run};
use sha2::{Digest, Sha256};

pub enum RunbookActionUpdate {
    AwaitingApproval { proposal_json: String },
    Running,
    Finished { attempt_id: String },
    Cancelled { attempt_id: Option<String> },
    Failed { attempt_id: String, handback_json: String },
}

fn prerequisites_satisfied(conn: &Connection, run: &str, step: &str) -> Result<bool> {
    let unmet: bool = conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM runbook_step_states s, json_each(s.after_json) dep
            LEFT JOIN runbook_step_states p
                ON p.run_id = s.run_id AND p.step_id = dep.value AND p.active = 1
            WHERE s.run_id = ?1 AND s.step_id = ?2
                AND (p.step_id IS NULL OR p.check_stale = 1
                    OR p.state NOT IN ('CHECKED', 'UNVERIFIABLE_DONE'))
        )",
        params![run, step],
        |r| r.get(0),
    )?;
    Ok(!unmet)
}

fn proposal_sha256(proposal_json: &str) -> String {
    format!("{:x}", Sha256::digest(proposal_json.as_bytes()))
}

/// Checks do not end an action attempt. Its last action lifecycle event is the
/// durable contract, even when a check has already verified the step. Claims
/// and other audit events never participate in contract discovery.
fn running_contract(conn: &Connection, run: &str, step: &str) -> Result<Option<serde_json::Value>> {
    let event: Option<(String, String)> = conn
        .query_row(
            "SELECT event_kind, detail_json FROM runbook_step_events
         WHERE run_id = ?1 AND step_id = ?2
             AND ((actor = 'action' AND event_kind IN (
                    'AWAITING_APPROVAL', 'AGENT_RUNNING',
                    'action_finished', 'action_failed', 'action_cancelled'))
                 OR event_kind = 'retired')
         ORDER BY rowid DESC LIMIT 1",
            params![run, step],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let contract: Option<serde_json::Value> = event
        .filter(|(kind, _)| kind == "AGENT_RUNNING")
        .map(|(_, detail)| serde_json::from_str(&detail).map_err(anyhow::Error::from))
        .transpose()?;
    let (check, act): (String, Option<String>) = conn.query_row(
        "SELECT check_fingerprint_sha256, act_fingerprint_sha256 FROM runbook_step_states
         WHERE run_id = ?1 AND step_id = ?2",
        params![run, step],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(contract.filter(|c| {
        c["check_fingerprint_sha256"].as_str() == Some(check.as_str())
            && c["act_fingerprint_sha256"].as_str() == act.as_deref()
    }))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Caller authorizes execution before recording Running. Payloads contain
    /// redacted declarative requests/handbacks, never credentials or shell output.
    /// Starting records the current document digest. Terminal updates identify
    /// the running attempt; Finished and Failed also keep the start digest so a
    /// prose-only edit does not invalidate them, while Cancelled also accepts
    /// the current document digest. Running returns the new attempt id.
    pub fn record_runbook_action(
        &self,
        run: &str,
        step: &str,
        definition_sha256: &str,
        update: &RunbookActionUpdate,
    ) -> Result<Option<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = require_run(&tx, run)?;
        let previous = active_step(&tx, run, step)?;
        let current: String = tx.query_row("SELECT definition_sha256 FROM runbook_runs WHERE id = ?1", [run], |r| {
            r.get(0)
        })?;
        let contract = running_contract(&tx, run, step)?;
        let starting = matches!(
            update,
            RunbookActionUpdate::AwaitingApproval { .. } | RunbookActionUpdate::Running
        );
        if starting {
            anyhow::ensure!(current == definition_sha256, "action definition changed");
            anyhow::ensure!(contract.is_none(), "an action is still running");
        } else {
            let contract_attempt = contract.as_ref().and_then(|c| c["attempt_id"].as_str());
            let contract_definition = contract.as_ref().and_then(|c| c["definition_sha256"].as_str());
            match update {
                RunbookActionUpdate::Finished { attempt_id } | RunbookActionUpdate::Failed { attempt_id, .. } => {
                    anyhow::ensure!(contract.is_some(), "only a running action can finish");
                    anyhow::ensure!(
                        contract_attempt == Some(attempt_id.as_str()),
                        "action attempt is no longer running"
                    );
                    anyhow::ensure!(
                        contract_definition == Some(definition_sha256),
                        "action contract changed"
                    );
                }
                RunbookActionUpdate::Cancelled {
                    attempt_id: Some(attempt_id),
                } => {
                    anyhow::ensure!(
                        contract.is_some(),
                        "only pending approval or a running action can be cancelled"
                    );
                    anyhow::ensure!(
                        contract_attempt == Some(attempt_id.as_str()),
                        "action attempt is no longer running"
                    );
                    anyhow::ensure!(
                        contract_definition == Some(definition_sha256) || current == definition_sha256,
                        "action contract changed"
                    );
                }
                RunbookActionUpdate::Cancelled { attempt_id: None } => {
                    anyhow::ensure!(
                        contract.is_none(),
                        "a running action can only be cancelled with its attempt id"
                    );
                    anyhow::ensure!(
                        previous.state == crate::runbooks::StepState::AwaitingApproval,
                        "only pending approval or a running action can be cancelled"
                    );
                }
                RunbookActionUpdate::AwaitingApproval { .. } | RunbookActionUpdate::Running => unreachable!(),
            }
        }
        let (state, proposal, handback, event_proposal, event_pending_proposal, attempt_id) = match update {
            RunbookActionUpdate::AwaitingApproval { proposal_json } => {
                anyhow::ensure!(
                    matches!(
                        previous.state,
                        crate::runbooks::StepState::Ready
                            | crate::runbooks::StepState::Failed
                            | crate::runbooks::StepState::Regressed
                    ),
                    "step cannot prepare an action in its current state"
                );
                anyhow::ensure!(
                    prerequisites_satisfied(&tx, run, step)?,
                    "step prerequisites are not satisfied"
                );
                serde_json::from_str::<serde_json::Value>(proposal_json)?;
                (
                    "AWAITING_APPROVAL",
                    Some(proposal_json.as_str()),
                    None,
                    Some(proposal_sha256(proposal_json)),
                    Some(proposal_json.as_str()),
                    None,
                )
            }
            RunbookActionUpdate::Running => {
                anyhow::ensure!(
                    matches!(
                        previous.state,
                        crate::runbooks::StepState::AwaitingApproval | crate::runbooks::StepState::Ready
                    ),
                    "step cannot start an action in its current state"
                );
                anyhow::ensure!(
                    prerequisites_satisfied(&tx, run, step)?,
                    "step prerequisites are not satisfied"
                );
                let pending = previous.pending_proposal_json.as_deref();
                let attempt_id = next_id("rba");
                (
                    "AGENT_RUNNING",
                    pending,
                    None,
                    pending.map(proposal_sha256),
                    pending,
                    Some(attempt_id),
                )
            }
            RunbookActionUpdate::Finished { attempt_id } => {
                anyhow::ensure!(contract.is_some(), "only a running action can finish");
                let state = if previous.state == crate::runbooks::StepState::Checked {
                    "CHECKED"
                } else if previous.check_kind == "none" {
                    "READY"
                } else {
                    "CHECKING"
                };
                (state, None, None, None, None, Some(attempt_id.clone()))
            }
            RunbookActionUpdate::Cancelled { attempt_id } => {
                anyhow::ensure!(
                    previous.state == crate::runbooks::StepState::AwaitingApproval || contract.is_some(),
                    "only pending approval or a running action can be cancelled"
                );
                let running = contract.is_some();
                let state = if previous.state == crate::runbooks::StepState::Checked {
                    "CHECKED"
                } else if running {
                    match previous.state {
                        crate::runbooks::StepState::Regressed => "REGRESSED",
                        crate::runbooks::StepState::Failed => "FAILED",
                        _ if previous.satisfied_at.is_some() => "REGRESSED",
                        _ => "READY",
                    }
                } else {
                    "READY"
                };
                (state, None, None, None, None, attempt_id.clone())
            }
            RunbookActionUpdate::Failed {
                attempt_id,
                handback_json,
            } => {
                anyhow::ensure!(contract.is_some(), "only a running action can hand back");
                serde_json::from_str::<serde_json::Value>(handback_json)?;
                (
                    if previous.state == crate::runbooks::StepState::Checked {
                        "CHECKED"
                    } else {
                        "FAILED"
                    },
                    None,
                    Some(handback_json.as_str()),
                    None,
                    None,
                    Some(attempt_id.clone()),
                )
            }
        };
        tx.execute(
            "UPDATE runbook_step_states SET state = ?3, pending_proposal_json = ?4,
            handback_json = ?5, updated_at = ?6 WHERE run_id = ?1 AND step_id = ?2",
            params![run, step, state, proposal, handback, now_string()],
        )?;
        event_with_proposal(
            &tx,
            run,
            step,
            match update {
                RunbookActionUpdate::Finished { .. } => "action_finished",
                RunbookActionUpdate::Failed { .. } => "action_failed",
                RunbookActionUpdate::Cancelled { .. } => "action_cancelled",
                _ => state,
            },
            "action",
            state,
            EventProposal {
                sha256: event_proposal.as_deref(),
                pending_proposal: event_pending_proposal,
                attempt_id: attempt_id.as_deref(),
            },
        )?;
        self.finish_runbook_write(&tx, run)?;
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(attempt_id)
    }
}
