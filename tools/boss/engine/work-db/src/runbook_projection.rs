use super::*;
use boss_engine_storage_values::runbook::{RunbookStepSummaryInput, StepActorKind, summarize_runbook_steps};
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
    let active: Vec<&boss_engine_storage_values::runbook::RunbookStepState> =
        steps.iter().filter(|s| s.active).collect();
    let needs_inline_fallback = active.iter().any(|s| s.title.is_empty() || s.actor.is_empty());
    let definition = if needs_inline_fallback {
        boss_runbook_format::parse(&task.description)
            .ok()
            .filter(|parsed| parsed.is_runbook)
    } else {
        None
    };
    let def_by_id: HashMap<&str, &boss_runbook_format::Step> = definition
        .as_ref()
        .map(|parsed| parsed.steps.iter().map(|step| (step.id.as_str(), step)).collect())
        .unwrap_or_default();
    let counts = summarize_runbook_steps(active.iter().map(|step| {
        let fallback = def_by_id.get(step.step_id.as_str()).copied();
        let actor = if !step.actor.is_empty() {
            StepActorKind::from_persisted(&step.actor)
        } else {
            match fallback.map(|def| &def.actor) {
                Some(ActorKind::Person { .. }) => StepActorKind::Person,
                Some(ActorKind::Agent) => StepActorKind::Agent,
                Some(ActorKind::Either) => StepActorKind::Either,
                None => StepActorKind::Unspecified,
            }
        };
        let title = if !step.title.is_empty() {
            step.title.as_str()
        } else {
            fallback.map(|def| def.title.as_str()).unwrap_or("")
        };
        RunbookStepSummaryInput {
            step_id: &step.step_id,
            title,
            state: step.state,
            check_stale: step.check_stale,
            actor,
        }
    }));
    let can_complete = !task.status.is_terminal()
        && !parking::is_parked(conn, &task.id)?
        && counts.applicable_total > 0
        && counts.unverifiable_done > 0
        && counts.checked + counts.unverifiable_done == counts.applicable_total
        && deps::gating_prereqs_for(conn, &task.id)?.is_empty();
    Ok(Some(boss_protocol::NavigatorRunbook {
        applicable_total: counts.applicable_total,
        checked: counts.checked,
        unverifiable_done: counts.unverifiable_done,
        owner_actionable_steps: counts.owner_actionable_steps,
        active_actions: counts.active_actions,
        awaiting_approval: counts.awaiting_approval,
        regressed: counts.regressed,
        next_step_label: counts.next_step_label,
        can_complete,
    }))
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
