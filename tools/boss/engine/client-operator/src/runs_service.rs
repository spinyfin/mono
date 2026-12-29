//! `boss.client.v1.RunsService` read handlers and caller policies.

use std::sync::Arc;

use boss_client_grpc::auth_interceptor::CallerIdentity;
use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{CoordinatorAccess, ExecutionStatus, FrontendEvent, FrontendRequest};
use boss_protocol_client_convert::{
    proposal_kind_from_proto, proposal_state_from_proto, task_field_audit_row_to_proto, work_execution_to_proto,
    work_run_to_proto, worker_proposal_to_proto,
};
use boss_protocol_client_operator::v1::runs_service_server::RunsService;
use boss_protocol_client_operator::v1::{
    ExecutionWithRuns, GetExecutionTranscriptRequest, GetExecutionTranscriptResponse, GetWorkerProposalRequest,
    GetWorkerProposalResponse, ListExecutionsRequest, ListExecutionsResponse, ListWorkerProposalsRequest,
    ListWorkerProposalsResponse, ProposalKind, ProposalState, TranscriptFormat,
};
use boss_work_db::{RECONCILIATION_PROPERTY, WorkDb};
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::transcript::build_transcript_response;

const fn local_read_policy(path: &'static str) -> MethodPolicy {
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
    local_read_policy("/boss.client.v1.RunsService/ListExecutions"),
    local_read_policy("/boss.client.v1.RunsService/ListWorkerProposals"),
    local_read_policy("/boss.client.v1.RunsService/GetWorkerProposal"),
    local_read_policy("/boss.client.v1.RunsService/GetExecutionTranscript"),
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

fn validate_required_id(value: &str, field: &str) -> Result<(), Box<Status>> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(Box::new(Status::invalid_argument(format!("invalid {field}"))));
    }
    Ok(())
}

fn resolve_work_item_strict(db: &WorkDb, work_item_id: &str) -> Result<String, Box<Status>> {
    db.resolve_work_item_ref_strict(work_item_id).map_err(|error| {
        let message = error.to_string();
        if message.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER) {
            Box::new(Status::not_found(message))
        } else {
            Box::new(Status::invalid_argument(message))
        }
    })
}

fn caller_peer_pid<T>(request: &Request<T>) -> Option<i32> {
    match request.extensions().get::<CallerIdentity>() {
        Some(CallerIdentity::LocalUnix { credentials, .. }) => credentials.pid,
        _ => None,
    }
}

#[tonic::async_trait]
impl RunsService for RunsServiceImpl {
    async fn list_executions(
        &self,
        request: Request<ListExecutionsRequest>,
    ) -> Result<Response<ListExecutionsResponse>, Status> {
        let work_item_id = request.into_inner().work_item_id;
        validate_required_id(&work_item_id, "work_item_id").map_err(|err| *err)?;
        let runtime = self.runtime.clone();
        let response = tokio::task::spawn_blocking(move || {
            let db = runtime.read_db()?;
            let resolved_id = resolve_work_item_strict(&db, &work_item_id)?;
            let executions = db.list_executions(Some(&resolved_id)).map_err(|error| {
                tracing::error!(%error, work_item_id = %resolved_id, "failed to list executions");
                Box::new(Status::internal("listing executions failed"))
            })?;
            let mut rows = Vec::with_capacity(executions.len());
            for exec in executions {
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
                rows.push(ExecutionWithRuns {
                    execution: Some(work_execution_to_proto(&exec)),
                    runs,
                });
            }
            let reconciliation = db
                .list_task_field_audit(&resolved_id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id = %resolved_id, "failed to list reconciliation history");
                    Box::new(Status::internal("listing reconciliation history failed"))
                })?
                .into_iter()
                .filter(|row| row.property == RECONCILIATION_PROPERTY)
                .map(|row| task_field_audit_row_to_proto(&row))
                .collect();
            Ok::<_, Box<Status>>(ListExecutionsResponse {
                work_item_id: resolved_id,
                executions: rows,
                reconciliation,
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

        let runtime = self.runtime.clone();
        let response = tokio::task::spawn_blocking(move || {
            let db = runtime.read_db()?;
            let work_item_id = req
                .work_item_id
                .as_deref()
                .map(|id| resolve_work_item_strict(&db, id))
                .transpose()?;
            let proposals = db
                .list_worker_proposals(req.execution_id.as_deref(), work_item_id.as_deref(), kind, state, limit)
                .map_err(|error| {
                    tracing::error!(%error, "failed to list worker proposals");
                    Box::new(Status::internal("listing worker proposals failed"))
                })?;
            Ok::<_, Box<Status>>(ListWorkerProposalsResponse {
                proposals: proposals.iter().map(worker_proposal_to_proto).collect(),
            })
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
                let response = tokio::task::spawn_blocking(move || {
                    build_transcript_response(
                        run_id,
                        transcript_path,
                        tail,
                        truncated,
                        driver.as_deref(),
                        format,
                        no_tools,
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
}
