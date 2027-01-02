//! `boss.client.v1.WorkCatalogService` handler and caller policy.

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_protocol_client_convert::{project_plan_record_to_proto, selected_product_to_proto};
use boss_protocol_client_operator::v1::work_catalog_service_server::WorkCatalogService;
use boss_protocol_client_operator::v1::{
    GetProjectPlanRequest, GetProjectPlanResponse, GetSelectedProductRequest, GetSelectedProductResponse,
};
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{caller_peer_pid, operator_read, read, read_policy, resolve_work_item};

/// Per-operation caller policies for `WorkCatalogService`.
pub const POLICIES: &[MethodPolicy] = &[
    crate::read::operator_request("/boss.client.v1.WorkCatalogService/RevealWorkItem"),
    crate::read::operator_request("/boss.client.v1.WorkCatalogService/OpenDocument"),
    read_policy("/boss.client.v1.WorkCatalogService/GetProjectPlan"),
    operator_read("/boss.client.v1.WorkCatalogService/GetSelectedProduct"),
];

#[derive(Clone)]
pub struct WorkCatalogServiceImpl {
    runtime: Arc<dyn OperatorRuntime>,
}

impl WorkCatalogServiceImpl {
    pub fn new(runtime: Arc<dyn OperatorRuntime>) -> Self {
        Self { runtime }
    }
}

#[tonic::async_trait]
impl WorkCatalogService for WorkCatalogServiceImpl {
    async fn reveal_work_item(
        &self,
        request: Request<boss_protocol_client_operator::v1::RevealWorkItemRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::RevealWorkItemResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::reveal_work_item_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::reveal_work_item_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }
    async fn open_document(
        &self,
        request: Request<boss_protocol_client_operator::v1::OpenDocumentRequest>,
    ) -> Result<Response<boss_protocol_client_operator::v1::OpenDocumentResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let body = boss_protocol_client_convert::open_document_from_proto(request.into_inner())
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, body.into())
            .await
            .map_err(|e| *e)?;
        crate::runs_control::open_document_response(event)
            .map(Response::new)
            .map_err(|e| *e)
    }

    async fn get_project_plan(
        &self,
        request: Request<GetProjectPlanRequest>,
    ) -> Result<Response<GetProjectPlanResponse>, Status> {
        let design_task_id = request.into_inner().design_task_id;
        if design_task_id.trim().is_empty() || design_task_id.chars().any(char::is_control) {
            return Err(Status::invalid_argument("invalid design_task_id"));
        }
        read(&self.runtime, move |db| {
            let resolved_id = resolve_work_item(&db, &design_task_id)?;
            let plan = db.project_plan_for_design_task(&resolved_id).map_err(|error| {
                tracing::error!(%error, design_task_id = %resolved_id, "failed to read stored project plan");
                Box::new(Status::internal("reading stored project plan failed"))
            })?;
            Ok(GetProjectPlanResponse {
                design_task_id: resolved_id,
                project_plan: plan.as_ref().map(project_plan_record_to_proto),
            })
        })
        .await
        .map_err(|error| *error)
    }

    async fn get_selected_product(
        &self,
        request: Request<GetSelectedProductRequest>,
    ) -> Result<Response<GetSelectedProductResponse>, Status> {
        let peer_pid = caller_peer_pid(&request);
        let event = self
            .runtime
            .dispatch_local_request(peer_pid, FrontendRequest::GetSelectedProduct)
            .await
            .map_err(|error| *error)?;
        match event {
            FrontendEvent::SelectedProductResult { state } => Ok(Response::new(GetSelectedProductResponse {
                state: Some(selected_product_to_proto(&state)),
            })),
            FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                Err(Status::failed_precondition(message))
            }
            FrontendEvent::WorkerTierDenied { denial } => Err(Status::permission_denied(denial.message)),
            other => Err(Status::internal(format!(
                "unexpected GetSelectedProduct response: {other:?}"
            ))),
        }
    }
}
