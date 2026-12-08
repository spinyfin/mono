//! `bossctl work executions` — full execution history for a work item.

use super::*;

/// Full execution history for a work item, oldest first. Opens `state.db`
/// directly via [`crate::open_state_db`] (same resolution `metrics`/`hosts`
/// use), so it works even when the engine is wedged.
pub(crate) fn work_executions(json: bool, state_root: Option<PathBuf>, work_item_id: &str) -> Result<()> {
    let db = open_state_db(state_root)?;
    // Strict choke point: only work-item ids (not exec_…). A typo that is
    // not a friendly form and not a known primary id hard-errors instead
    // of querying with the literal and printing an empty list.
    let work_item_id = db
        .resolve_work_item_ref_strict(work_item_id)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let executions = db.list_executions(Some(&work_item_id)).context("listing executions")?;
    let rows: Vec<ExecutionRow> = executions
        .into_iter()
        .map(|exec| {
            // A pre-start failure records its error only on the run row, so
            // load runs when the execution itself carries no error text.
            let needs_runs = exec.status == boss_protocol::ExecutionStatus::Failed
                && exec.last_error.as_deref().is_none_or(|text| text.trim().is_empty());
            let runs = if needs_runs {
                db.list_runs(&exec.id).context("listing execution runs")?
            } else {
                Vec::new()
            };
            Ok(ExecutionRow { exec, runs })
        })
        .collect::<Result<_>>()?;
    let reconciliation: Vec<_> = db
        .list_task_field_audit(&work_item_id)
        .context("listing reconciliation history")?
        .into_iter()
        .filter(|row| row.property == boss_engine::work::RECONCILIATION_PROPERTY)
        .collect();

    if json {
        let entries: Vec<&WorkExecution> = rows.iter().map(|row| &row.exec).collect();
        println!(
            "{}",
            serde_json::json!({
                "work_item_id": work_item_id,
                "executions": entries,
                "reconciliation": reconciliation,
            })
        );
    } else if rows.is_empty() {
        println!("no executions for {work_item_id}");
    } else {
        for row in &rows {
            print_execution_history_row(&row.exec, &row.runs);
        }
    }
    if !json && !reconciliation.is_empty() {
        println!("Reconciliation history:");
        for row in reconciliation {
            println!("  {}", row.detail.as_deref().unwrap_or(""));
        }
    }
    Ok(())
}

struct ExecutionRow {
    exec: WorkExecution,
    runs: Vec<boss_protocol::WorkRun>,
}

/// Text rendering of one execution history row, shared with
/// `boss task executions` through `boss_client::execution_lines`.
fn print_execution_history_row(exec: &WorkExecution, runs: &[boss_protocol::WorkRun]) {
    for line in boss_client::execution_lines::history_row_lines(exec, runs, "local") {
        println!("{line}");
    }
}
