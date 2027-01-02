//! `boss.client.v1.RunsService` worker-inspection handlers delegating to the
//! engine's existing admission check and request handlers.

use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_protocol_client_convert::{
    hosted_pane_status_to_proto, launch_prompt_state_to_proto, launch_prompt_summary_to_proto,
    live_status_debug_report_to_proto, live_worker_state_to_proto, probe_delivery_state_to_proto,
    probe_resume_evidence_to_proto, task_runtime_to_proto, tmux_worker_status_to_proto, work_execution_to_proto,
    work_item_attention_item_to_proto, work_item_to_json, work_run_to_proto, worker_pool_entry_to_proto,
    workspace_pool_entry_to_proto,
};
use boss_protocol_client_operator::v1::{
    GetExecutionRequest, GetExecutionResponse, GetLaunchPromptRequest, GetLaunchPromptResponse,
    GetLiveStatusDiagnosticsResponse, GetPoolSummariesRequest, GetPoolSummariesResponse, GetProbeStatusRequest,
    GetProbeStatusResponse, GetRunRequest, GetRunResponse, GetTaskRuntimeRequest, GetTaskRuntimeResponse,
    GetWorkItemDetailRequest, GetWorkItemDetailResponse, ListLiveWorkersResponse, ListRunsRequest, ListRunsResponse,
    ListWorkItemAttentionItemsRequest, ListWorkItemAttentionItemsResponse, ListWorkerPanesRequest,
    ListWorkerPanesResponse,
};
use tonic::{Response, Status};

use crate::OperatorRuntime;
use crate::runs_service::validate_required_id;

fn unexpected_event(verb: &str, event: FrontendEvent) -> Box<Status> {
    Box::new(match event {
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Status::failed_precondition(message)
        }
        FrontendEvent::WorkerTierDenied { denial } => Status::permission_denied(denial.message),
        other => Status::internal(format!("unexpected {verb} response: {other:?}")),
    })
}

async fn dispatch(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    request: FrontendRequest,
) -> Result<FrontendEvent, Box<Status>> {
    runtime.dispatch_local_request(peer_pid, request).await
}

pub(crate) async fn list_live_workers(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
) -> Result<Response<ListLiveWorkersResponse>, Box<Status>> {
    match dispatch(runtime, peer_pid, FrontendRequest::ListWorkerLiveStates).await? {
        FrontendEvent::WorkerLiveStatesList { sequence, states, .. } => Ok(Response::new(ListLiveWorkersResponse {
            sequence,
            states: states.iter().map(live_worker_state_to_proto).collect(),
        })),
        other => Err(unexpected_event("ListLiveWorkers", other)),
    }
}

pub(crate) async fn list_worker_panes(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: ListWorkerPanesRequest,
) -> Result<Response<ListWorkerPanesResponse>, Box<Status>> {
    if !req.include_hosted && !req.include_tmux {
        return Err(Box::new(Status::invalid_argument(
            "at least one of include_hosted or include_tmux must be set",
        )));
    }
    let hosted_panes = if req.include_hosted {
        match dispatch(runtime, peer_pid, FrontendRequest::ListHostedPaneStatuses).await? {
            FrontendEvent::HostedPaneStatusList { panes } => panes.iter().map(hosted_pane_status_to_proto).collect(),
            other => return Err(unexpected_event("ListWorkerPanes(hosted)", other)),
        }
    } else {
        Vec::new()
    };
    let tmux_statuses = if req.include_tmux {
        match dispatch(runtime, peer_pid, FrontendRequest::ListTmuxWorkerStatuses).await? {
            FrontendEvent::TmuxWorkerStatusesList { statuses } => {
                statuses.iter().map(tmux_worker_status_to_proto).collect()
            }
            other => return Err(unexpected_event("ListWorkerPanes(tmux)", other)),
        }
    } else {
        Vec::new()
    };
    Ok(Response::new(ListWorkerPanesResponse {
        hosted_panes,
        tmux_statuses,
    }))
}

pub(crate) async fn get_execution(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: GetExecutionRequest,
) -> Result<Response<GetExecutionResponse>, Box<Status>> {
    validate_required_id(&req.id, "id")?;
    match dispatch(runtime, peer_pid, FrontendRequest::GetExecution { id: req.id }).await? {
        FrontendEvent::ExecutionResult { execution } => Ok(Response::new(GetExecutionResponse {
            execution: Some(work_execution_to_proto(&execution)),
        })),
        other => Err(unexpected_event("GetExecution", other)),
    }
}

pub(crate) async fn get_run(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: GetRunRequest,
) -> Result<Response<GetRunResponse>, Box<Status>> {
    validate_required_id(&req.id, "id")?;
    match dispatch(runtime, peer_pid, FrontendRequest::GetRun { id: req.id }).await? {
        FrontendEvent::RunResult { run } => Ok(Response::new(GetRunResponse {
            run: Some(work_run_to_proto(&run)),
        })),
        other => Err(unexpected_event("GetRun", other)),
    }
}

pub(crate) async fn list_runs(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: ListRunsRequest,
) -> Result<Response<ListRunsResponse>, Box<Status>> {
    validate_required_id(&req.execution_id, "execution_id")?;
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::ListRuns {
            execution_id: req.execution_id,
        },
    )
    .await?
    {
        FrontendEvent::RunsList { execution_id, runs } => Ok(Response::new(ListRunsResponse {
            execution_id,
            runs: runs.iter().map(work_run_to_proto).collect(),
        })),
        other => Err(unexpected_event("ListRuns", other)),
    }
}

pub(crate) async fn get_task_runtime(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: GetTaskRuntimeRequest,
) -> Result<Response<GetTaskRuntimeResponse>, Box<Status>> {
    validate_required_id(&req.work_item_id, "work_item_id")?;
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::GetTaskRuntime {
            work_item_id: req.work_item_id,
        },
    )
    .await?
    {
        FrontendEvent::TaskRuntimeResult { runtime } => Ok(Response::new(GetTaskRuntimeResponse {
            runtime: Some(task_runtime_to_proto(&runtime)),
        })),
        other => Err(unexpected_event("GetTaskRuntime", other)),
    }
}

pub(crate) async fn get_pool_summaries(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: GetPoolSummariesRequest,
) -> Result<Response<GetPoolSummariesResponse>, Box<Status>> {
    if !req.include_workers && !req.include_workspaces {
        return Err(Box::new(Status::invalid_argument(
            "at least one of include_workers or include_workspaces must be set",
        )));
    }
    let worker_pools = if req.include_workers {
        match dispatch(runtime, peer_pid, FrontendRequest::WorkerPoolSummary).await? {
            FrontendEvent::WorkerPoolSummaryResult { pools } => pools.iter().map(worker_pool_entry_to_proto).collect(),
            other => return Err(unexpected_event("GetPoolSummaries(workers)", other)),
        }
    } else {
        Vec::new()
    };
    let workspaces = if req.include_workspaces {
        match dispatch(runtime, peer_pid, FrontendRequest::WorkspacePoolSummary).await? {
            FrontendEvent::WorkspacePoolSummaryResult { workspaces } => {
                workspaces.iter().map(workspace_pool_entry_to_proto).collect()
            }
            other => return Err(unexpected_event("GetPoolSummaries(workspaces)", other)),
        }
    } else {
        Vec::new()
    };
    Ok(Response::new(GetPoolSummariesResponse {
        worker_pools,
        workspaces,
    }))
}

pub(crate) async fn get_launch_prompt(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: GetLaunchPromptRequest,
) -> Result<Response<GetLaunchPromptResponse>, Box<Status>> {
    validate_required_id(&req.execution_id, "execution_id")?;
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::GetExecutionLaunchPrompt {
            execution_id: req.execution_id,
            launch_id: req.launch_id,
        },
    )
    .await?
    {
        FrontendEvent::ExecutionLaunchPrompt {
            execution_id,
            state,
            launch,
            prompt,
        } => Ok(Response::new(GetLaunchPromptResponse {
            execution_id,
            state: launch_prompt_state_to_proto(state) as i32,
            launch: launch.as_ref().map(launch_prompt_summary_to_proto),
            prompt,
        })),
        other => Err(unexpected_event("GetLaunchPrompt", other)),
    }
}

pub(crate) async fn get_probe_status(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: GetProbeStatusRequest,
) -> Result<Response<GetProbeStatusResponse>, Box<Status>> {
    validate_required_id(&req.probe_id, "probe_id")?;
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::ProbeStatus { probe_id: req.probe_id },
    )
    .await?
    {
        FrontendEvent::ProbeStatusResult {
            run_id,
            probe_id,
            state,
            urgent,
            detail,
            submitted,
            resumed,
        } => Ok(Response::new(GetProbeStatusResponse {
            run_id,
            probe_id,
            state: probe_delivery_state_to_proto(state) as i32,
            urgent,
            detail,
            submitted,
            resumed: resumed.map(|value| probe_resume_evidence_to_proto(value) as i32),
        })),
        other => Err(unexpected_event("GetProbeStatus", other)),
    }
}

pub(crate) async fn get_live_status_diagnostics(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
) -> Result<Response<GetLiveStatusDiagnosticsResponse>, Box<Status>> {
    match dispatch(runtime, peer_pid, FrontendRequest::DebugLiveStatusPipeline).await? {
        FrontendEvent::LiveStatusDebugReportEvent { report } => Ok(Response::new(GetLiveStatusDiagnosticsResponse {
            report: Some(live_status_debug_report_to_proto(&report)),
        })),
        other => Err(unexpected_event("GetLiveStatusDiagnostics", other)),
    }
}

pub(crate) async fn get_work_item_detail(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: GetWorkItemDetailRequest,
) -> Result<Response<GetWorkItemDetailResponse>, Box<Status>> {
    validate_required_id(&req.work_item, "work_item")?;
    match dispatch(runtime, peer_pid, FrontendRequest::GetWorkItem { id: req.work_item }).await? {
        FrontendEvent::WorkItemResult { item } => {
            let work_item_json = work_item_to_json(&item).map_err(|err| Box::new(Status::internal(err.to_string())))?;
            Ok(Response::new(GetWorkItemDetailResponse { work_item_json }))
        }
        other => Err(unexpected_event("GetWorkItemDetail", other)),
    }
}

pub(crate) async fn list_work_item_attention_items(
    runtime: &dyn OperatorRuntime,
    peer_pid: Option<i32>,
    req: ListWorkItemAttentionItemsRequest,
) -> Result<Response<ListWorkItemAttentionItemsResponse>, Box<Status>> {
    validate_required_id(&req.work_item_id, "work_item_id")?;
    let request = FrontendRequest::ListAttentionItemsForWorkItem {
        work_item_id: req.work_item_id,
    };
    match dispatch(runtime, peer_pid, request).await? {
        FrontendEvent::AttentionItemsForWorkItemList { work_item_id, items } => {
            Ok(Response::new(ListWorkItemAttentionItemsResponse {
                work_item_id,
                items: items.iter().map(work_item_attention_item_to_proto).collect(),
            }))
        }
        other => Err(unexpected_event("ListWorkItemAttentionItems", other)),
    }
}
