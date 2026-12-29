//! `bossctl work executions` — full execution history for a work item.

use boss_protocol_client_convert::{task_field_audit_row_from_proto, work_execution_from_proto, work_run_from_proto};
use boss_protocol_client_operator::v1::ListExecutionsRequest;
use boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient;

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, request};

use super::*;

const LIST_EXECUTIONS_PATH: &str = "/boss.client.v1.RunsService/ListExecutions";

/// Full execution history for a work item, oldest first. Calls
/// `RunsService.ListExecutions` over the engine's client API; falls back to
/// the previous direct `state.db` read **only** when the engine reports
/// `client_operator_api` disabled.
pub(crate) async fn work_executions(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    work_item_id: &str,
) -> Result<()> {
    let api =
        ApiClient::connect_for_state(socket_path, state_root.as_deref(), PermissionHint::CoordinatorAllowed).await?;
    let client = RunsServiceClient::new(api.channel());
    let outcome = api
        .call_outcome(LIST_EXECUTIONS_PATH, || {
            let mut client = client.clone();
            let body = ListExecutionsRequest {
                work_item_id: work_item_id.to_owned(),
            };
            async move { client.list_executions(request(body)).await }
        })
        .await?;
    match outcome {
        ApiCallOutcome::Ok(response) => {
            let response = response.into_inner();
            let rows: Vec<ExecutionRow> = response
                .executions
                .into_iter()
                .map(|row| {
                    let exec = work_execution_from_proto(
                        row.execution
                            .ok_or_else(|| anyhow::anyhow!("missing execution in ListExecutions response"))?,
                    )
                    .context("decoding execution")?;
                    let runs = row.runs.into_iter().map(work_run_from_proto).collect();
                    Ok(ExecutionRow { exec, runs })
                })
                .collect::<Result<_>>()?;
            let reconciliation: Vec<boss_protocol::TaskFieldAuditRow> = response
                .reconciliation
                .into_iter()
                .map(task_field_audit_row_from_proto)
                .collect();
            print!(
                "{}",
                format_work_executions(json, &response.work_item_id, &rows, &reconciliation)
            );
            Ok(())
        }
        ApiCallOutcome::DisabledByFlag { .. } => work_executions_from_db(json, state_root, work_item_id),
    }
}

/// Direct `state.db` read for `work executions`, kept only while the
/// `client_operator_api` kill switch is off.
fn work_executions_from_db(json: bool, state_root: Option<PathBuf>, work_item_id: &str) -> Result<()> {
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

    print!(
        "{}",
        format_work_executions(json, &work_item_id, &rows, &reconciliation)
    );
    Ok(())
}

pub(crate) fn format_work_executions(
    json: bool,
    work_item_id: &str,
    rows: &[ExecutionRow],
    reconciliation: &[boss_protocol::TaskFieldAuditRow],
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if json {
        let entries: Vec<&WorkExecution> = rows.iter().map(|row| &row.exec).collect();
        let _ = writeln!(
            out,
            "{}",
            serde_json::json!({
                "work_item_id": work_item_id,
                "executions": entries,
                "reconciliation": reconciliation,
            })
        );
    } else if rows.is_empty() {
        let _ = writeln!(out, "no executions for {work_item_id}");
    } else {
        for row in rows {
            for line in boss_client::execution_lines::history_row_lines(&row.exec, &row.runs, "local") {
                let _ = writeln!(out, "{line}");
            }
        }
    }
    if !json && !reconciliation.is_empty() {
        let _ = writeln!(out, "Reconciliation history:");
        for row in reconciliation {
            let _ = writeln!(out, "  {}", row.detail.as_deref().unwrap_or(""));
        }
    }
    out
}

pub(crate) struct ExecutionRow {
    pub(crate) exec: WorkExecution,
    pub(crate) runs: Vec<boss_protocol::WorkRun>,
}
