//! Persistence boundary for action runners; actions cannot write CHECKED.
use super::*;
use crate::runbooks::{active_step, event, require_run};

pub enum RunbookActionUpdate {
    AwaitingApproval { proposal_json: String },
    Running,
    Cancelled,
    Failed { handback_json: String },
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Caller authorizes execution before recording Running. Payloads contain
    /// redacted declarative requests/handbacks, never credentials or shell output.
    pub fn record_runbook_action(
        &self,
        run: &str,
        step: &str,
        definition_sha256: &str,
        update: &RunbookActionUpdate,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = require_run(&tx, run)?;
        let previous = active_step(&tx, run, step)?;
        let current: String = tx.query_row("SELECT definition_sha256 FROM runbook_runs WHERE id = ?1", [run], |r| {
            r.get(0)
        })?;
        anyhow::ensure!(current == definition_sha256, "action definition changed");
        let (state, proposal, handback) = match update {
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
                serde_json::from_str::<serde_json::Value>(proposal_json)?;
                ("AWAITING_APPROVAL", Some(proposal_json), None)
            }
            RunbookActionUpdate::Running => {
                anyhow::ensure!(
                    matches!(
                        previous.state,
                        crate::runbooks::StepState::AwaitingApproval | crate::runbooks::StepState::Ready
                    ),
                    "step cannot start an action in its current state"
                );
                ("AGENT_RUNNING", None, None)
            }
            RunbookActionUpdate::Cancelled => {
                anyhow::ensure!(
                    previous.state == crate::runbooks::StepState::AwaitingApproval,
                    "only pending approval can be cancelled"
                );
                ("READY", None, None)
            }
            RunbookActionUpdate::Failed { handback_json } => {
                anyhow::ensure!(
                    previous.state == crate::runbooks::StepState::AgentRunning,
                    "only a running action can hand back"
                );
                serde_json::from_str::<serde_json::Value>(handback_json)?;
                ("FAILED", None, Some(handback_json))
            }
        };
        tx.execute(
            "UPDATE runbook_step_states SET state = ?3, pending_proposal_json = ?4,
            handback_json = ?5, updated_at = ?6 WHERE run_id = ?1 AND step_id = ?2",
            params![run, step, state, proposal, handback, now_string()],
        )?;
        event(&tx, run, step, state, "action", state)?;
        self.finish_runbook_write(&tx, run, &task)?;
        let mut pending = PendingEvents::new();
        stage_task_board_change(&mut pending, &tx, &task.id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}
