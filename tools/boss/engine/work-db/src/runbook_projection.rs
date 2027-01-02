use super::*;
use boss_engine_storage_values::runbook::StepState;
use boss_runbook_format::ActorKind;
use std::collections::HashMap;

/// Reads the persisted active set, excluding retired ids and stale verification.
pub(crate) fn project(conn: &Connection, task: &Task) -> Result<Option<boss_protocol::NavigatorRunbook>> {
    if !task.human_driven || task.deleted_at.is_some() || !crate::flags::enabled(conn)? {
        return Ok(None);
    }
    let run: Option<String> = conn
        .query_row("SELECT id FROM runbook_runs WHERE work_item_id = ?1", [&task.id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(run) = run else {
        return Ok(None);
    };
    let steps = crate::runbooks::steps(conn, &run)?;
    let definition = boss_runbook_format::parse(&task.description)
        .ok()
        .filter(|parsed| parsed.is_runbook);
    let def_by_id: HashMap<&str, &boss_runbook_format::Step> = definition
        .as_ref()
        .map(|parsed| parsed.steps.iter().map(|step| (step.id.as_str(), step)).collect())
        .unwrap_or_default();
    let mut projection = boss_protocol::NavigatorRunbook::default();
    let active: Vec<&boss_engine_storage_values::runbook::RunbookStepState> =
        steps.iter().filter(|s| s.active).collect();
    for step in &active {
        projection.applicable_total += 1;
        let actor = def_by_id.get(step.step_id.as_str()).map(|def| &def.actor);
        match step.state {
            StepState::Checked if !step.check_stale => projection.checked += 1,
            StepState::UnverifiableDone if !step.check_stale => projection.unverifiable_done += 1,
            StepState::Regressed => {
                projection.regressed += 1;
                projection.owner_actionable_steps += 1;
            }
            StepState::AwaitingApproval => {
                projection.awaiting_approval += 1;
                projection.owner_actionable_steps += 1;
            }
            StepState::Failed => projection.owner_actionable_steps += 1,
            StepState::Ready if matches!(actor, Some(ActorKind::Person { .. }) | Some(ActorKind::Either)) => {
                projection.owner_actionable_steps += 1;
            }
            StepState::AgentRunning => projection.active_actions += 1,
            _ => {}
        }
    }
    projection.next_step_label = pick_next_step_label(&active, &def_by_id);
    projection.can_complete = !task.status.is_terminal()
        && !parking::is_parked(conn, &task.id)?
        && projection.applicable_total > 0
        && projection.unverifiable_done > 0
        && projection.checked + projection.unverifiable_done == projection.applicable_total
        && deps::gating_prereqs_for(conn, &task.id)?.is_empty();
    Ok(Some(projection))
}

fn pick_next_step_label(
    steps: &[&boss_engine_storage_values::runbook::RunbookStepState],
    def_by_id: &HashMap<&str, &boss_runbook_format::Step>,
) -> String {
    let actor_of = |step: &boss_engine_storage_values::runbook::RunbookStepState| {
        def_by_id.get(step.step_id.as_str()).map(|def| &def.actor)
    };
    let pick = |predicate: &dyn Fn(&boss_engine_storage_values::runbook::RunbookStepState) -> bool| {
        steps.iter().copied().find(|step| predicate(step))
    };
    let next = pick(&|s| s.state == StepState::AwaitingApproval)
        .or_else(|| pick(&|s| s.state == StepState::Regressed))
        .or_else(|| pick(&|s| s.state == StepState::Failed))
        .or_else(|| pick(&|s| s.state == StepState::Ready && !matches!(actor_of(s), Some(ActorKind::Agent))))
        .or_else(|| pick(&|s| s.state == StepState::Ready && matches!(actor_of(s), Some(ActorKind::Agent))))
        .or_else(|| pick(&|s| s.state == StepState::AgentRunning))
        .or_else(|| pick(&|s| s.state == StepState::Checking))
        .or_else(|| pick(&|s| s.state == StepState::Blocked));
    next.map(|step| {
        let title = def_by_id
            .get(step.step_id.as_str())
            .map(|def| def.title.as_str())
            .unwrap_or("");
        format!("{}: {title}", step.step_id)
    })
    .unwrap_or_default()
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Engine-computed runbook card projection for one live human-driven task.
    pub fn runbook_projection(&self, task_id: &str) -> Result<Option<boss_protocol::NavigatorRunbook>> {
        let conn = self.connect()?;
        let Some(task) = query_task(&conn, task_id)? else {
            return Ok(None);
        };
        project(&conn, &task)
    }
}
