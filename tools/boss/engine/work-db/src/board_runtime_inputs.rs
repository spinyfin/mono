//! Execution inputs for one board pass, read as sets in the same snapshot.
use super::*;

#[derive(Default)]
pub(crate) struct RuntimeInputs {
    pub execution: Option<WorkExecution>,
    pub latest_run: Option<(String, String)>,
    pub previous_outcome: Option<(String, Option<String>)>,
    pub gated_wait: Option<crate::queued_wait::DispatchWait>,
}

/// Select the same execution as the single-item projection: prefer a live
/// worker, then the latest non-abandoned execution, then an abandoned one.
/// Every probe is indexed by work item; unrelated execution history is not read.
pub(crate) fn load(
    conn: &Connection,
    ids: &[&str],
    roots: &HashMap<String, crate::wait_root::WaitRoot>,
    now: i64,
) -> Result<HashMap<String, RuntimeInputs>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = format!(
        "SELECT {} FROM json_each(?1) requested
         CROSS JOIN work_executions we ON we.id = COALESCE(
             (SELECT id FROM work_executions INDEXED BY work_executions_live_work_item_idx
              WHERE work_item_id = requested.value AND kind != 'progression'
                AND status IN ('running', 'waiting_human')
              ORDER BY created_at DESC, id DESC LIMIT 1),
             (SELECT id FROM work_executions WHERE work_item_id = requested.value
                AND kind != 'progression' AND status != 'abandoned'
              ORDER BY created_at DESC, id DESC LIMIT 1),
             (SELECT id FROM work_executions WHERE work_item_id = requested.value
                AND kind != 'progression'
              ORDER BY created_at DESC, id DESC LIMIT 1))",
        crate::executions_runs::EXECUTION_COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let executions = collect_rows(stmt.query_map([serde_json::to_string(ids)?], map_execution)?)?;
    let mut waits = crate::queued_wait::for_gated_many(conn, &executions, roots, now)?;
    let mut inputs: HashMap<_, _> = ids
        .iter()
        .map(|id| ((*id).to_owned(), RuntimeInputs::default()))
        .collect();
    for execution in executions {
        let id = execution.work_item_id.clone();
        inputs.insert(
            id.clone(),
            RuntimeInputs {
                gated_wait: waits.remove(&id),
                execution: Some(execution),
                ..RuntimeInputs::default()
            },
        );
    }
    load_run_inputs(conn, &mut inputs)?;
    Ok(inputs)
}

fn load_run_inputs(conn: &Connection, inputs: &mut HashMap<String, RuntimeInputs>) -> Result<()> {
    let ids: Vec<_> = inputs
        .values()
        .filter_map(|input| input.execution.as_ref().map(|e| &e.id))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT e.work_item_id, r.id, r.status, r.finished_at,
                CASE WHEN p.cancel_reason IN ('waiting for prerequisites', 'dependency blocked')
                     THEN 'completed' ELSE p.status END, p.finished_at, p.kind
         FROM json_each(?1) requested
         CROSS JOIN work_executions e ON e.id = requested.value
         LEFT JOIN work_runs r ON r.id = (
             SELECT id FROM work_runs WHERE execution_id = e.id
             ORDER BY created_at DESC, id DESC LIMIT 1)
         LEFT JOIN work_executions p ON p.id = (
             SELECT id FROM work_executions
             WHERE r.id IS NULL AND e.status IN ('queued', 'ready', 'waiting_dependency')
               AND work_item_id = e.work_item_id AND id != e.id
               AND (created_at < e.created_at OR (created_at = e.created_at AND id < e.id))
             ORDER BY created_at DESC, id DESC LIMIT 1)",
    )?;
    let mut rows = stmt.query([serde_json::to_string(&ids)?])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let input = inputs
            .get_mut(&id)
            .expect("selected execution belongs to requested card");
        let execution = input.execution.as_ref().expect("selected execution exists");
        let run_id: Option<String> = row.get(1)?;
        let run_status: Option<String> = row.get(2)?;
        let run_finished: Option<String> = row.get(3)?;
        let previous_status: Option<String> = row.get(4)?;
        let previous_finished: Option<String> = row.get(5)?;
        let previous_kind: Option<String> = row.get(6)?;
        input.latest_run = run_id.zip(run_status.clone());
        input.previous_outcome = crate::queued_display::restart_outcome(
            execution,
            run_status.map(|status| (status, run_finished)),
            previous_status
                .zip(previous_kind)
                .map(|(status, kind)| (status, previous_finished, kind)),
        );
    }
    Ok(())
}
