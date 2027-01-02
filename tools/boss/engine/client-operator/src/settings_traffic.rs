//! Driver traffic, pacing, and Bedrock concurrency over the typed operator API.

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_protocol_client_convert::{
    ConvertError, driver_pacing_override_from_proto, driver_traffic_response_to_proto, driver_traffic_split_from_proto,
    traffic_level_from_proto,
};
use boss_protocol_client_operator::v1 as proto;
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{caller_peer_pid, convert_failed, engine_error, operator_read, operator_write, unexpected_event};

pub const POLICIES: &[MethodPolicy] = &[
    operator_read("/boss.client.v1.SettingsService/GetDriverTraffic"),
    operator_write("/boss.client.v1.SettingsService/SetDriverTrafficLevel"),
    operator_write("/boss.client.v1.SettingsService/SetDriverTrafficSplit"),
    operator_write("/boss.client.v1.SettingsService/SetDriverPacingOverride"),
    operator_write("/boss.client.v1.SettingsService/SetBedrockMaxWorkers"),
    operator_write("/boss.client.v1.SettingsService/SetOpenRouterWeeklyBudget"),
    operator_write("/boss.client.v1.SettingsService/SetBedrockMonthlyBudget"),
    operator_write("/boss.client.v1.SettingsService/SetOpenRouterMaxWorkers"),
];

const REFUSED: &str = "driver traffic split request refused";
const FAILED: &str = "driver traffic split request failed";

pub(crate) async fn get_driver_traffic(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::GetDriverTrafficRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    traffic_response(
        runtime
            .dispatch_local_request(caller_peer_pid(&request), FrontendRequest::GetDriverTrafficSplit)
            .await?,
    )
}

pub(crate) async fn set_driver_traffic_level(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetDriverTrafficLevelRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let level = traffic_level_from_proto(body.level).map_err(convert_failed)?;
    traffic_response(
        runtime
            .dispatch_local_request(
                peer_pid,
                FrontendRequest::SetDriverTrafficLevel {
                    driver: body.driver,
                    level,
                },
            )
            .await?,
    )
}

pub(crate) async fn set_driver_traffic_split(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetDriverTrafficSplitRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let split = driver_traffic_split_from_proto(
        body.split
            .ok_or_else(|| convert_failed(ConvertError::MissingField("split")))?,
    )
    .map_err(convert_failed)?;
    traffic_response(
        runtime
            .dispatch_local_request(peer_pid, FrontendRequest::SetDriverTrafficSplit { split })
            .await?,
    )
}

pub(crate) async fn set_driver_pacing_override(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetDriverPacingOverrideRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let override_mode = driver_pacing_override_from_proto(
        body.override_mode
            .ok_or_else(|| convert_failed(ConvertError::MissingField("override_mode")))?,
    )
    .map_err(convert_failed)?;
    traffic_response(
        runtime
            .dispatch_local_request(
                peer_pid,
                FrontendRequest::SetDriverPacingOverride {
                    driver: body.driver,
                    override_mode,
                },
            )
            .await?,
    )
}

pub(crate) async fn set_bedrock_max_workers(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetBedrockMaxWorkersRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    traffic_response(
        runtime
            .dispatch_local_request(
                peer_pid,
                FrontendRequest::SetBedrockMaxWorkers {
                    max_workers: body.max_workers,
                },
            )
            .await?,
    )
}

pub(crate) async fn set_open_router_weekly_budget(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetOpenRouterWeeklyBudgetRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    traffic_response(
        runtime
            .dispatch_local_request(
                peer_pid,
                FrontendRequest::SetOpenRouterWeeklyBudget {
                    limit_usd: body.limit_usd,
                },
            )
            .await?,
    )
}

pub(crate) async fn set_bedrock_monthly_budget(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetBedrockMonthlyBudgetRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    traffic_response(
        runtime
            .dispatch_local_request(
                peer_pid,
                FrontendRequest::SetBedrockMonthlyBudget {
                    limit_usd: body.limit_usd,
                },
            )
            .await?,
    )
}

pub(crate) async fn set_open_router_max_workers(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetOpenRouterMaxWorkersRequest>,
) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    traffic_response(
        runtime
            .dispatch_local_request(
                peer_pid,
                FrontendRequest::SetOpenRouterMaxWorkers {
                    max_workers: body.max_workers,
                },
            )
            .await?,
    )
}

fn traffic_response(event: FrontendEvent) -> Result<Response<proto::DriverTrafficResponse>, Box<Status>> {
    match engine_error(REFUSED, FAILED, event)? {
        FrontendEvent::DriverTrafficSplitResult { split, routing, levels } => Ok(Response::new(
            driver_traffic_response_to_proto(split, &routing, &levels),
        )),
        other => Err(unexpected_event("driver traffic", &other)),
    }
}
