//! Typed operator RPCs that ask the macOS app to check, install, and
//! restart into a new Boss release. Relayed through one `EngineToAppRequest`
//! kind; the app owns join/idempotency of an in-flight update.

use std::time::Duration;

use crate::OperatorRuntime;
use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy};
use boss_feature_flags::OPERATOR_APP_UPDATE_FLAG;
use boss_protocol::{
    AppUpdateInput, AppUpdateOp, AppUpdatePhase, AppUpdateResult, CoordinatorAccess, EngineToAppRequest,
    EngineToAppResponse,
};
use boss_protocol_client_operator::v1 as proto;
use tonic::{Request, Response, Status};

/// Wait budget for the app to accept the request and reply. Matches
/// `reveal`: long enough for the app to snapshot state, short enough that
/// an old app that never learned this kind fails as "too old" instead of
/// hanging.
const APP_UPDATE_WAIT: Duration = Duration::from_secs(8);

pub const POLICIES: &[MethodPolicy] = &[
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/StartAppUpdate",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: Some(OPERATOR_APP_UPDATE_FLAG),
    },
    MethodPolicy {
        path: "/boss.client.v1.SettingsService/GetAppUpdateStatus",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: Some(OPERATOR_APP_UPDATE_FLAG),
    },
];

pub(crate) async fn start(
    runtime: &dyn OperatorRuntime,
    request: Request<proto::StartAppUpdateRequest>,
) -> Result<Response<proto::AppUpdateResponse>, Box<Status>> {
    let op = if request.get_ref().check_only {
        AppUpdateOp::Check
    } else {
        AppUpdateOp::Start
    };
    relay(runtime, op).await
}

pub(crate) async fn status(
    runtime: &dyn OperatorRuntime,
    _request: Request<proto::GetAppUpdateStatusRequest>,
) -> Result<Response<proto::AppUpdateResponse>, Box<Status>> {
    relay(runtime, AppUpdateOp::Status).await
}

async fn relay(
    runtime: &dyn OperatorRuntime,
    op: AppUpdateOp,
) -> Result<Response<proto::AppUpdateResponse>, Box<Status>> {
    let response = runtime
        .send_to_app(EngineToAppRequest::AppUpdate(AppUpdateInput { op }), APP_UPDATE_WAIT)
        .await?;
    match response {
        EngineToAppResponse::AppUpdate { result: Ok(result) } => {
            Ok(Response::new(to_proto(result, runtime.engine_version())))
        }
        EngineToAppResponse::AppUpdate { result: Err(error) } => Err(Box::new(Status::internal(error.to_string()))),
        other => Err(Box::new(Status::internal(format!(
            "app returned unexpected response for app_update: {other:?}"
        )))),
    }
}

fn to_proto(result: AppUpdateResult, engine_version: String) -> proto::AppUpdateResponse {
    proto::AppUpdateResponse {
        status: phase_to_proto(result.status).into(),
        from: result.from,
        to: result.to,
        attempt: result.attempt,
        reason: result.reason,
        app_version: result.app_version,
        engine_version,
    }
}

fn phase_to_proto(phase: AppUpdatePhase) -> proto::AppUpdateStatus {
    match phase {
        AppUpdatePhase::Idle => proto::AppUpdateStatus::Idle,
        AppUpdatePhase::Checking => proto::AppUpdateStatus::Checking,
        AppUpdatePhase::Available => proto::AppUpdateStatus::Available,
        AppUpdatePhase::Downloading => proto::AppUpdateStatus::Downloading,
        AppUpdatePhase::Installing => proto::AppUpdateStatus::Installing,
        AppUpdatePhase::Restarting => proto::AppUpdateStatus::Restarting,
        AppUpdatePhase::UpToDate => proto::AppUpdateStatus::UpToDate,
        AppUpdatePhase::Failed => proto::AppUpdateStatus::Failed,
        AppUpdatePhase::RolledBack => proto::AppUpdateStatus::RolledBack,
        AppUpdatePhase::Refused => proto::AppUpdateStatus::Refused,
    }
}
