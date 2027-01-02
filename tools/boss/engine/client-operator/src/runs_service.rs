//! `boss.client.v1.RunsService` read handlers and caller policies.

use std::sync::Arc;

use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy, paginate_by_bytes};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{CoordinatorAccess, ExecutionStatus, FrontendEvent, FrontendRequest};
use boss_protocol_client::DEFAULT_PAGE_BYTES;
use boss_protocol_client_convert::{
    proposal_kind_from_proto, proposal_state_from_proto, task_field_audit_row_to_proto, work_execution_to_proto,
    work_run_to_proto, worker_proposal_to_proto,
};
use boss_protocol_client_operator::v1::runs_service_server::RunsService;
use boss_protocol_client_operator::v1::{
    ExecutionWithRuns, GetExecutionRequest, GetExecutionResponse, GetExecutionTranscriptRequest,
    GetExecutionTranscriptResponse, GetLaunchPromptRequest, GetLaunchPromptResponse, GetLiveStatusDiagnosticsRequest,
    GetLiveStatusDiagnosticsResponse, GetPoolSummariesRequest, GetPoolSummariesResponse, GetProbeStatusRequest,
    GetProbeStatusResponse, GetRunRequest, GetRunResponse, GetTaskRuntimeRequest, GetTaskRuntimeResponse,
    GetWorkerProposalRequest, GetWorkerProposalResponse, ListExecutionsRequest, ListExecutionsResponse,
    ListLiveWorkersRequest, ListLiveWorkersResponse, ListRunsRequest, ListRunsResponse, ListWorkerPanesRequest,
    ListWorkerPanesResponse, ListWorkerProposalsRequest, ListWorkerProposalsResponse, ProposalKind, ProposalState,
    TranscriptFormat,
};
use boss_work_db::RECONCILIATION_PROPERTY;
use prost::Message as _;
use tonic::{Request, Response, Status};

use crate::read::caller_peer_pid;
use crate::runs_inspection;
use crate::transcript::build_transcript_response;
use crate::{OperatorRuntime, resolve_work_item_strict};

const fn local_read_policy(path: &'static str) -> MethodPolicy {
    MethodPolicy {
        path,
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: None,
    }
}

const fn gated_local_read_policy(path: &'static str) -> MethodPolicy {
    MethodPolicy {
        path,
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    }
}

/// Per-operation caller policies for `RunsService`.
pub const POLICIES: &[MethodPolicy] = &[
    crate::read::operator_request("/boss.client.v1.RunsService/ListWorkExecutions"),
    crate::read::operator_request("/boss.client.v1.RunsService/RequestExecution"),
    crate::read::operator_request("/boss.client.v1.RunsService/CancelExecution"),
    crate::read::operator_request("/boss.client.v1.RunsService/ClearPredecessor"),
    crate::read::operator_request("/boss.client.v1.RunsService/StopRun"),
    crate::read::operator_request("/boss.client.v1.RunsService/HoldRun"),
    crate::read::operator_request("/boss.client.v1.RunsService/ReleaseHoldRun"),
    crate::read::operator_request("/boss.client.v1.RunsService/ReapRun"),
    crate::read::operator_request("/boss.client.v1.RunsService/ProbeRun"),
    crate::read::operator_request("/boss.client.v1.RunsService/FocusWorkerPane"),
    crate::read::operator_request("/boss.client.v1.RunsService/SendWorkerInput"),
    crate::read::operator_request("/boss.client.v1.RunsService/InterruptWorker"),
    crate::read::operator_request("/boss.client.v1.RunsService/RetirePane"),
    local_read_policy("/boss.client.v1.RunsService/ListExecutions"),
    local_read_policy("/boss.client.v1.RunsService/ListWorkerProposals"),
    local_read_policy("/boss.client.v1.RunsService/GetWorkerProposal"),
    local_read_policy("/boss.client.v1.RunsService/GetExecutionTranscript"),
    gated_local_read_policy("/boss.client.v1.RunsService/ListLiveWorkers"),
    gated_local_read_policy("/boss.client.v1.RunsService/ListWorkerPanes"),
    gated_local_read_policy("/boss.client.v1.RunsService/GetExecution"),
    gated_local_read_policy("/boss.client.v1.RunsService/GetRun"),
    gated_local_read_policy("/boss.client.v1.RunsService/ListRuns"),
    gated_local_read_policy("/boss.client.v1.RunsService/GetTaskRuntime"),
    gated_local_read_policy("/boss.client.v1.RunsService/GetPoolSummaries"),
    gated_local_read_policy("/boss.client.v1.RunsService/GetLaunchPrompt"),
    gated_local_read_policy("/boss.client.v1.RunsService/GetProbeStatus"),
    gated_local_read_policy("/boss.client.v1.RunsService/GetLiveStatusDiagnostics"),
];

#[derive(Clone)]
pub struct RunsServiceImpl {
    runtime: Arc<dyn OperatorRuntime>,
}

impl RunsServiceImpl {
    pub fn new(runtime: Arc<dyn OperatorRuntime>) -> Self {
        Self { runtime }
    }
}

pub(crate) fn validate_required_id(value: &str, field: &str) -> Result<(), Box<Status>> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(Box::new(Status::invalid_argument(format!("invalid {field}"))));
    }
    Ok(())
}

#[tonic::async_trait]
impl RunsService for RunsServiceImpl {
    async fn list_work_executions(
        &self,
        request: Request<boss_protocol_client_operator::v1::ListWorkExecutionsRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::ListWorkExecutionsResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::list_work_executions_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        boss_protocol_client_convert::list_work_executions_reply_to_proto(event)
            .map(Response::new)
            .map_err(|e| *crate::runs_control::reply_error(e))
    }

    async fn request_execution(
        &self,
        request: Request<boss_protocol_client_operator::v1::RequestExecutionRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::WorkExecutionResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::request_execution_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::request_execution_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn cancel_execution(
        &self,
        request: Request<boss_protocol_client_operator::v1::CancelExecutionRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::WorkExecutionResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::cancel_execution_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::cancel_execution_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn clear_predecessor(
        &self,
        request: Request<boss_protocol_client_operator::v1::ClearPredecessorRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::ClearPredecessorResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::clear_predecessor_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::clear_predecessor_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn stop_run(
        &self,
        request: Request<boss_protocol_client_operator::v1::StopRunRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::RunControlResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::stop_run_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::stop_run_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn hold_run(
        &self,
        request: Request<boss_protocol_client_operator::v1::HoldRunRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::HoldRunResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::hold_run_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::hold_run_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn release_hold_run(
        &self,
        request: Request<boss_protocol_client_operator::v1::ReleaseHoldRunRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::RunControlResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::release_hold_run_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::release_hold_run_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn reap_run(
        &self,
        request: Request<boss_protocol_client_operator::v1::ReapRunRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::ReapRunResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::reap_run_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::reap_run_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn probe_run(
        &self,
        request: Request<boss_protocol_client_operator::v1::ProbeRunRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::ProbeRunResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::probe_run_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::probe_run_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn focus_worker_pane(
        &self,
        request: Request<boss_protocol_client_operator::v1::FocusWorkerPaneRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::WorkerPaneControlResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::focus_worker_pane_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::focus_worker_pane_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn send_worker_input(
        &self,
        request: Request<boss_protocol_client_operator::v1::SendWorkerInputRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::SendWorkerInputResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::send_worker_input_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::send_worker_input_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn interrupt_worker(
        &self,
        request: Request<boss_protocol_client_operator::v1::InterruptWorkerRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::WorkerPaneControlResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::interrupt_worker_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::interrupt_worker_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn retire_pane(
        &self,
        request: Request<boss_protocol_client_operator::v1::RetirePaneRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::RetirePaneResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::retire_pane_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::retire_pane_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }

    async fn list_executions(
        &self,
        request: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        let req = request.into_inner();
        let work_item_id = req.work_item_id;
        validate_required_id(&work_item_id, "work_item_id").map_err(|err| *err)?;
        let exec_offset = usize::try_from(req.offset).map_err(|_| Status::invalid_argument("offset out of range"))?;
        let recon_offset = usize::try_from(req.reconciliation_offset)
            .map_err(|_| Status::invalid_argument("reconciliation_offset out of range"))?;
        let runtime = self.runtime.clone();
        let response = tokio::task::spawn_blocking(move || {
            let db = runtime.read_db()?;
            let resolved_id = resolve_work_item_strict(&db, &work_item_id)?;
            let executions = db.list_executions(Some(&resolved_id)).map_err(|error| {
                tracing::error!(%error, work_item_id = %resolved_id, "failed to list executions");
                Box::new(Status::internal("listing executions failed"))
            })?;
            let mut rows = Vec::new();
            let mut used = 0usize;
            let total_execs = executions.len();
            let mut next_offset = None;
            for exec in executions.into_iter().skip(exec_offset) {
                let needs_runs = exec.status == ExecutionStatus::Failed
                    && exec.last_error.as_deref().is_none_or(|text| text.trim().is_empty());
                let runs = if needs_runs {
                    db.list_runs(&exec.id)
                        .map_err(|error| {
                            tracing::error!(%error, execution_id = %exec.id, "failed to list execution runs");
                            Box::new(Status::internal("listing execution runs failed"))
                        })?
                        .iter()
                        .map(work_run_to_proto)
                        .collect()
                } else {
                    Vec::new()
                };
                let row = ExecutionWithRuns {
                    execution: Some(work_execution_to_proto(&exec)),
                    runs,
                };
                let size = row.encoded_len().saturating_add(16);
                if !rows.is_empty() && used.saturating_add(size) > DEFAULT_PAGE_BYTES {
                    next_offset = Some((exec_offset + rows.len()) as u64);
                    break;
                }
                used = used.saturating_add(size);
                rows.push(row);
            }
            if next_offset.is_none() && exec_offset < total_execs && exec_offset + rows.len() < total_execs {
                next_offset = Some((exec_offset + rows.len()) as u64);
            }
            let (reconciliation, next_reconciliation_offset) = if next_offset.is_some() {
                (Vec::new(), Some(recon_offset as u64))
            } else {
                let all_recon: Vec<_> = db
                    .list_task_field_audit(&resolved_id)
                    .map_err(|error| {
                        tracing::error!(%error, work_item_id = %resolved_id, "failed to list reconciliation history");
                        Box::new(Status::internal("listing reconciliation history failed"))
                    })?
                    .into_iter()
                    .filter(|row| row.property == RECONCILIATION_PROPERTY)
                    .map(|row| task_field_audit_row_to_proto(&row))
                    .collect();
                paginate_by_bytes(all_recon, recon_offset, DEFAULT_PAGE_BYTES.saturating_sub(used))
            };
            Ok::<_, Box<Status>>(ListExecutionsResponse {
                work_item_id: resolved_id,
                executions: rows,
                reconciliation,
                next_offset,
                next_reconciliation_offset,
            })
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn list_worker_proposals(
        &self,
        request: Request<ListWorkerProposalsRequest>,
    ) -> Result<Response<ListWorkerProposalsResponse>, Status> {
        let req = request.into_inner();
        if let Some(exec_id) = req.execution_id.as_deref() {
            validate_required_id(exec_id, "execution_id").map_err(|err| *err)?;
        }
        if let Some(work_item_id) = req.work_item_id.as_deref() {
            validate_required_id(work_item_id, "work_item_id").map_err(|err| *err)?;
        }
        let kind = if req.kind == ProposalKind::Unspecified as i32 {
            None
        } else {
            Some(proposal_kind_from_proto(req.kind).map_err(|err| Status::invalid_argument(err.to_string()))?)
        };
        let state = if req.state == ProposalState::Unspecified as i32 {
            None
        } else {
            Some(proposal_state_from_proto(req.state).map_err(|err| Status::invalid_argument(err.to_string()))?)
        };
        let limit = req
            .limit
            .map(|value| usize::try_from(value).map_err(|_| Box::new(Status::invalid_argument("limit out of range"))))
            .transpose()
            .map_err(|err| *err)?;

        let offset = usize::try_from(req.offset).map_err(|_| Status::invalid_argument("offset out of range"))?;
        let runtime = self.runtime.clone();
        let response = tokio::task::spawn_blocking(move || {
            let db = runtime.read_db()?;
            let work_item_id = req
                .work_item_id
                .as_deref()
                .map(|id| resolve_work_item_strict(&db, id))
                .transpose()?;
            let all_proposals: Vec<_> = db
                .list_worker_proposals(req.execution_id.as_deref(), work_item_id.as_deref(), kind, state, limit)
                .map_err(|error| {
                    tracing::error!(%error, "failed to list worker proposals");
                    Box::new(Status::internal("listing worker proposals failed"))
                })?
                .iter()
                .map(worker_proposal_to_proto)
                .collect();
            let (proposals, next_offset) = paginate_by_bytes(all_proposals, offset, DEFAULT_PAGE_BYTES);
            Ok::<_, Box<Status>>(ListWorkerProposalsResponse { proposals, next_offset })
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn get_worker_proposal(
        &self,
        request: Request<GetWorkerProposalRequest>,
    ) -> Result<Response<GetWorkerProposalResponse>, Status> {
        let proposal_id = request.into_inner().proposal_id;
        validate_required_id(&proposal_id, "proposal_id").map_err(|err| *err)?;
        let runtime = self.runtime.clone();
        let response = tokio::task::spawn_blocking(move || {
            let db = runtime.read_db()?;
            let proposal = db.get_worker_proposal(&proposal_id).map_err(|error| {
                let message = error.to_string();
                if message.starts_with("unknown proposal:") {
                    Box::new(Status::not_found(message))
                } else {
                    tracing::error!(%error, %proposal_id, "failed to read worker proposal");
                    Box::new(Status::internal("reading worker proposal failed"))
                }
            })?;
            Ok::<_, Box<Status>>(GetWorkerProposalResponse {
                proposal: Some(worker_proposal_to_proto(&proposal)),
            })
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn get_execution_transcript(
        &self,
        request: Request<GetExecutionTranscriptRequest>,
    ) -> Result<Response<GetExecutionTranscriptResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let req = request.into_inner();
        validate_required_id(&req.run_id, "run_id").map_err(|err| *err)?;
        let format = TranscriptFormat::try_from(req.format)
            .map_err(|_| Status::invalid_argument(format!("unknown transcript format {}", req.format)))?;
        let lines = usize::try_from(req.lines).map_err(|_| Status::invalid_argument("lines out of range"))?;

        let event = self
            .runtime
            .dispatch_local_request(
                peer_pid,
                FrontendRequest::TailRunTranscript {
                    run_id: req.run_id,
                    lines,
                },
            )
            .await
            .map_err(|error| *error)?;
        match event {
            FrontendEvent::RunTranscriptTail {
                run_id,
                transcript_path,
                lines: tail,
                truncated,
                driver,
            } => {
                let no_tools = req.no_tools;
                let chunk_offset = req.chunk_offset;
                let max_response_bytes = req.max_response_bytes;
                let response = tokio::task::spawn_blocking(move || {
                    build_transcript_response(
                        run_id,
                        transcript_path,
                        tail,
                        truncated,
                        driver.as_deref(),
                        format,
                        no_tools,
                        chunk_offset,
                        max_response_bytes,
                    )
                })
                .await
                .map_err(|error| Status::internal(error.to_string()))?
                .map_err(|err| *err)?;
                Ok(Response::new(response))
            }
            FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                Err(Status::failed_precondition(message))
            }
            other => Err(Status::internal(format!("unexpected transcript response: {other:?}"))),
        }
    }

    async fn list_live_workers(
        &self,
        request: Request<ListLiveWorkersRequest>,
    ) -> Result<Response<ListLiveWorkersResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::list_live_workers(self.runtime.as_ref(), peer_pid)
            .await
            .map_err(|err| *err)
    }

    async fn list_worker_panes(
        &self,
        request: Request<ListWorkerPanesRequest>,
    ) -> Result<Response<ListWorkerPanesResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::list_worker_panes(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn get_execution(
        &self,
        request: Request<GetExecutionRequest>,
    ) -> Result<Response<GetExecutionResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::get_execution(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn get_run(&self, request: Request<GetRunRequest>) -> Result<Response<GetRunResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::get_run(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn list_runs(&self, request: Request<ListRunsRequest>) -> Result<Response<ListRunsResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::list_runs(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn get_task_runtime(
        &self,
        request: Request<GetTaskRuntimeRequest>,
    ) -> Result<Response<GetTaskRuntimeResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::get_task_runtime(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn get_pool_summaries(
        &self,
        request: Request<GetPoolSummariesRequest>,
    ) -> Result<Response<GetPoolSummariesResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::get_pool_summaries(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn get_launch_prompt(
        &self,
        request: Request<GetLaunchPromptRequest>,
    ) -> Result<Response<GetLaunchPromptResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::get_launch_prompt(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn get_probe_status(
        &self,
        request: Request<GetProbeStatusRequest>,
    ) -> Result<Response<GetProbeStatusResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::get_probe_status(self.runtime.as_ref(), peer_pid, request.into_inner())
            .await
            .map_err(|err| *err)
    }

    async fn get_live_status_diagnostics(
        &self,
        request: Request<GetLiveStatusDiagnosticsRequest>,
    ) -> Result<Response<GetLiveStatusDiagnosticsResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        runs_inspection::get_live_status_diagnostics(self.runtime.as_ref(), peer_pid)
            .await
            .map_err(|err| *err)
    }
}
