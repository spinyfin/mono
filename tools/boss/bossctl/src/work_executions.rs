//! `bossctl work executions` — full execution history for a work item.

use std::future::Future;

use boss_protocol_client_convert::{task_field_audit_row_from_proto, work_execution_from_proto, work_run_from_proto};
use boss_protocol_client_operator::v1::{ListExecutionsRequest, ListExecutionsResponse};

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, request};

use super::*;

const LIST_EXECUTIONS_PATH: &str = "/boss.client.v1.RunsService/ListExecutions";

enum CollectedExecutions {
    Ok {
        work_item_id: String,
        rows: Vec<ExecutionRow>,
        reconciliation: Vec<boss_protocol::TaskFieldAuditRow>,
    },
    DisabledByFlag,
}

async fn collect_work_executions<F, Fut>(work_item_id: &str, mut fetch_page: F) -> Result<CollectedExecutions>
where
    F: FnMut(u64, u64) -> Fut,
    Fut: Future<Output = Result<ApiCallOutcome<ListExecutionsResponse>>>,
{
    let mut offset = 0u64;
    let mut reconciliation_offset = 0u64;
    let mut resolved_work_item_id: Option<String> = None;
    let mut rows: Vec<ExecutionRow> = Vec::new();
    let mut reconciliation: Vec<boss_protocol::TaskFieldAuditRow> = Vec::new();
    loop {
        match fetch_page(offset, reconciliation_offset).await? {
            ApiCallOutcome::Ok(response) => {
                let next_offset = response.next_offset;
                let next_recon_offset = response.next_reconciliation_offset;
                if resolved_work_item_id.is_none() {
                    resolved_work_item_id = Some(response.work_item_id);
                }
                for row in response.executions {
                    let exec = work_execution_from_proto(
                        row.execution
                            .ok_or_else(|| anyhow::anyhow!("missing execution in ListExecutions response"))?,
                    )
                    .context("decoding execution")?;
                    let runs = row.runs.into_iter().map(work_run_from_proto).collect();
                    rows.push(ExecutionRow { exec, runs });
                }
                reconciliation.extend(response.reconciliation.into_iter().map(task_field_audit_row_from_proto));
                if next_offset.is_none() && next_recon_offset.is_none() {
                    return Ok(CollectedExecutions::Ok {
                        work_item_id: resolved_work_item_id.unwrap_or_else(|| work_item_id.to_owned()),
                        rows,
                        reconciliation,
                    });
                }
                let next_exec = next_offset.unwrap_or(rows.len() as u64);
                let next_recon = next_recon_offset.unwrap_or(reconciliation.len() as u64);
                if next_exec <= offset && next_recon <= reconciliation_offset {
                    anyhow::bail!("server returned non-advancing pagination offset for ListExecutions");
                }
                offset = next_exec;
                reconciliation_offset = next_recon;
            }
            ApiCallOutcome::DisabledByFlag { flag, message } => {
                if resolved_work_item_id.is_some() {
                    anyhow::bail!(
                        "engine disabled `{LIST_EXECUTIONS_PATH}` mid-read: {message}; run `bossctl flags set {flag} on`"
                    );
                }
                return Ok(CollectedExecutions::DisabledByFlag);
            }
        }
    }
}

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
    let client = api.runs_client();
    let collected = collect_work_executions(work_item_id, |offset, reconciliation_offset| {
        let api = &api;
        let client = client.clone();
        async move {
            let outcome = api
                .call_domain_outcome(LIST_EXECUTIONS_PATH, || {
                    let mut client = client.clone();
                    let body = ListExecutionsRequest {
                        work_item_id: work_item_id.to_owned(),
                        offset,
                        reconciliation_offset,
                    };
                    async move { client.list_executions(request(body)).await }
                })
                .await?;
            Ok(match outcome {
                ApiCallOutcome::Ok(response) => ApiCallOutcome::Ok(response.into_inner()),
                ApiCallOutcome::DisabledByFlag { flag, message } => ApiCallOutcome::DisabledByFlag { flag, message },
            })
        }
    })
    .await?;
    match collected {
        CollectedExecutions::Ok {
            work_item_id,
            rows,
            reconciliation,
        } => {
            print!(
                "{}",
                format_work_executions(json, &work_item_id, &rows, &reconciliation)
            );
            Ok(())
        }
        CollectedExecutions::DisabledByFlag => work_executions_from_db(json, state_root, work_item_id),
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

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol_client_convert::{task_field_audit_row_to_proto, work_execution_to_proto};
    use boss_protocol_client_operator::v1::ExecutionWithRuns;

    fn sample_exec(id: &str) -> ExecutionWithRuns {
        let exec = WorkExecution::builder()
            .id(id)
            .work_item_id("task_1")
            .kind(boss_protocol::ExecutionKind::TaskImplementation)
            .status(boss_protocol::ExecutionStatus::Completed)
            .repo_remote_url("git@github.com:spinyfin/mono.git")
            .cube_workspace_id("ws_1")
            .host_id("local")
            .created_at("1700000000")
            .build();
        ExecutionWithRuns {
            execution: Some(work_execution_to_proto(&exec)),
            runs: Vec::new(),
        }
    }

    fn sample_audit(detail: &str) -> boss_protocol_client_operator::v1::TaskFieldAuditRow {
        let row = boss_protocol::TaskFieldAuditRow::builder()
            .property("reconciliation")
            .actor("engine")
            .basis("reconcile")
            .changed_at("1700000060")
            .detail(detail)
            .build();
        task_field_audit_row_to_proto(&row)
    }

    fn serve_page(
        all_execs: &[ExecutionWithRuns],
        all_recon: &[boss_protocol_client_operator::v1::TaskFieldAuditRow],
        exec_offset: u64,
        recon_offset: u64,
        max_execs_per_page: usize,
        max_recon_per_page: usize,
    ) -> ListExecutionsResponse {
        let exec_start = exec_offset as usize;
        let executions: Vec<_> = all_execs
            .iter()
            .skip(exec_start)
            .take(max_execs_per_page)
            .cloned()
            .collect();
        let next_offset =
            (exec_start + executions.len() < all_execs.len()).then_some((exec_start + executions.len()) as u64);
        let (reconciliation, next_reconciliation_offset) = if next_offset.is_some() {
            (Vec::new(), Some(recon_offset))
        } else {
            let recon_start = recon_offset as usize;
            let page: Vec<_> = all_recon
                .iter()
                .skip(recon_start)
                .take(max_recon_per_page)
                .cloned()
                .collect();
            let next = (recon_start + page.len() < all_recon.len()).then_some((recon_start + page.len()) as u64);
            (page, next)
        };
        ListExecutionsResponse {
            work_item_id: "task_1".to_owned(),
            executions,
            reconciliation,
            next_offset,
            next_reconciliation_offset,
        }
    }

    #[tokio::test]
    async fn single_exec_page_with_reconciliation_spill_does_not_duplicate_executions() {
        let all_execs = vec![sample_exec("exec_1"), sample_exec("exec_2")];
        let all_recon = vec![sample_audit("r1"), sample_audit("r2"), sample_audit("r3")];
        let mut seen_requests = Vec::new();
        let collected = collect_work_executions("task_1", |exec_offset, recon_offset| {
            seen_requests.push((exec_offset, recon_offset));
            let page = serve_page(&all_execs, &all_recon, exec_offset, recon_offset, 10, 1);
            async move { Ok(ApiCallOutcome::Ok(page)) }
        })
        .await
        .unwrap();
        let CollectedExecutions::Ok {
            work_item_id,
            rows,
            reconciliation,
        } = collected
        else {
            panic!("expected Ok outcome");
        };
        assert_eq!(work_item_id, "task_1");
        assert_eq!(seen_requests, vec![(0, 0), (2, 1), (2, 2)]);
        let exec_ids: Vec<_> = rows.iter().map(|r| r.exec.id.as_str()).collect();
        assert_eq!(exec_ids, vec!["exec_1", "exec_2"]);
        let details: Vec<_> = reconciliation.iter().filter_map(|r| r.detail.as_deref()).collect();
        assert_eq!(details, vec!["r1", "r2", "r3"]);
    }

    #[tokio::test]
    async fn multi_page_executions_with_reconciliation_spill_returns_each_row_once() {
        let all_execs = vec![sample_exec("exec_1"), sample_exec("exec_2"), sample_exec("exec_3")];
        let all_recon = vec![sample_audit("r1"), sample_audit("r2"), sample_audit("r3")];
        let mut seen_requests = Vec::new();
        let collected = collect_work_executions("task_1", |exec_offset, recon_offset| {
            seen_requests.push((exec_offset, recon_offset));
            let page = serve_page(&all_execs, &all_recon, exec_offset, recon_offset, 2, 1);
            async move { Ok(ApiCallOutcome::Ok(page)) }
        })
        .await
        .unwrap();
        let CollectedExecutions::Ok {
            work_item_id,
            rows,
            reconciliation,
        } = collected
        else {
            panic!("expected Ok outcome");
        };
        assert_eq!(work_item_id, "task_1");
        assert_eq!(seen_requests, vec![(0, 0), (2, 0), (3, 1), (3, 2)]);
        let exec_ids: Vec<_> = rows.iter().map(|r| r.exec.id.as_str()).collect();
        assert_eq!(exec_ids, vec!["exec_1", "exec_2", "exec_3"]);
        let details: Vec<_> = reconciliation.iter().filter_map(|r| r.detail.as_deref()).collect();
        assert_eq!(details, vec!["r1", "r2", "r3"]);
    }
}
