//! `boss.client.v1.WorkCatalogService` handler and caller policy.

use std::sync::Arc;

use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::CoordinatorAccess;
use boss_protocol_client_convert::project_plan_record_to_proto;
use boss_protocol_client_operator::v1::work_catalog_service_server::WorkCatalogService;
use boss_protocol_client_operator::v1::{GetProjectPlanRequest, GetProjectPlanResponse};
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;

/// Per-operation caller policies for `WorkCatalogService`.
pub const POLICIES: &[MethodPolicy] = &[MethodPolicy {
    path: "/boss.client.v1.WorkCatalogService/GetProjectPlan",
    auth_mode: AuthMode::Standard,
    device_allowed: false,
    local_access: LocalAccess::CoordinatorPolicy {
        access: CoordinatorAccess::Allow,
        is_read: true,
    },
    kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
}];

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
    async fn get_project_plan(
        &self,
        request: Request<GetProjectPlanRequest>,
    ) -> Result<Response<GetProjectPlanResponse>, Status> {
        let design_task_id = request.into_inner().design_task_id;
        if design_task_id.trim().is_empty() || design_task_id.chars().any(char::is_control) {
            return Err(Status::invalid_argument("invalid design_task_id"));
        }
        let runtime = self.runtime.clone();
        let response = tokio::task::spawn_blocking(move || {
            let db = runtime.read_db()?;
            let resolved_id = db.resolve_work_item_ref_strict(&design_task_id).map_err(|error| {
                let message = error.to_string();
                if message.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER) {
                    Box::new(Status::not_found(message))
                } else {
                    Box::new(Status::invalid_argument(message))
                }
            })?;
            let plan = db.project_plan_for_design_task(&resolved_id).map_err(|error| {
                tracing::error!(%error, design_task_id = %resolved_id, "failed to read stored project plan");
                Box::new(Status::internal("reading stored project plan failed"))
            })?;
            Ok::<_, Box<Status>>(GetProjectPlanResponse {
                design_task_id: resolved_id,
                project_plan: plan.as_ref().map(project_plan_record_to_proto),
            })
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| *error)?;
        Ok(Response::new(response))
    }
}
