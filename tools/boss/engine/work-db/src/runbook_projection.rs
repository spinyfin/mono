use super::*;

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
    let mut projection = boss_protocol::NavigatorRunbook::default();
    for step in steps.iter().filter(|s| s.active) {
        use boss_engine_storage_values::runbook::StepState;
        projection.applicable_total += 1;
        match step.state {
            StepState::Checked if !step.check_stale => projection.checked += 1,
            StepState::UnverifiableDone if !step.check_stale => projection.unverifiable_done += 1,
            StepState::Regressed => projection.regressed += 1,
            StepState::AwaitingApproval => projection.awaiting_approval += 1,
            StepState::AgentRunning => projection.active_actions += 1,
            _ => {}
        }
    }
    projection.can_complete = !task.status.is_terminal()
        && !task.is_parked()
        && projection.applicable_total > 0
        && projection.unverifiable_done > 0
        && projection.checked + projection.unverifiable_done == projection.applicable_total
        && deps::gating_prereqs_for(conn, &task.id)?.is_empty();
    if projection.can_complete {
        let parked: bool = conn.query_row(
            &format!("SELECT {} FROM tasks t WHERE id = ?1", parking::parked_task_sql("t")),
            [&task.id],
            |r| r.get(0),
        )?;
        projection.can_complete = !parked;
    }
    Ok(Some(projection))
}
