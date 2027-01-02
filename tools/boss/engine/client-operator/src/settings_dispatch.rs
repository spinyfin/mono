//! Dispatch controls, conditions, stuck report, and settings over the typed
//! operator API. Each handler admits and dispatches the matching older
//! `FrontendRequest` through [`OperatorRuntime::dispatch_local_request`].

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::rpc::replies::{AutomationStateResult, DispatchConcurrencyResult, DispatchStateResult, SettingSet};
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_protocol_client_convert::{
    ConvertError, DispatchSnapshot, automation_state_to_proto, dispatch_concurrency_to_proto,
    dispatch_focus_action_from_proto, dispatch_focus_state_to_proto, dispatch_snapshot_to_proto,
    dispatch_state_to_proto, engine_condition_to_proto, optional_dispatch_pause_scope_from_proto, setting_set_to_proto,
    stuck_report_to_proto,
};
use boss_protocol_client_operator::v1 as proto;
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{caller_peer_pid, operator_read, operator_request, operator_write};

pub const POLICIES: &[MethodPolicy] = &[
    operator_read("/boss.client.v1.SettingsService/GetDispatchState"),
    operator_write("/boss.client.v1.SettingsService/SetDispatchPaused"),
    operator_write("/boss.client.v1.SettingsService/SetAutomationPaused"),
    operator_write("/boss.client.v1.SettingsService/UpdateDispatchFocus"),
    operator_request("/boss.client.v1.SettingsService/SetDispatchConcurrency"),
    operator_read("/boss.client.v1.SettingsService/GetConditions"),
    operator_read("/boss.client.v1.SettingsService/GetStuckReport"),
    operator_write("/boss.client.v1.SettingsService/SetSetting"),
];

fn convert_status(error: ConvertError) -> Box<Status> {
    Box::new(Status::invalid_argument(error.to_string()))
}

fn unexpected(op: &str, event: &FrontendEvent) -> Box<Status> {
    Box::new(Status::internal(format!("unexpected {op} response: {event:?}")))
}

fn required_event(event: FrontendEvent) -> Result<FrontendEvent, Box<Status>> {
    match event {
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(Box::new(Status::failed_precondition(message)))
        }
        FrontendEvent::WorkerTierDenied { denial } => Err(Box::new(Status::permission_denied(denial.message))),
        other => Ok(other),
    }
}

async fn dispatch(
    runtime: &Arc<dyn OperatorRuntime>,
    peer_pid: Option<i32>,
    request: FrontendRequest,
) -> Result<FrontendEvent, Box<Status>> {
    required_event(runtime.dispatch_local_request(peer_pid, request).await?)
}

async fn best_effort(
    runtime: &Arc<dyn OperatorRuntime>,
    peer_pid: Option<i32>,
    request: FrontendRequest,
) -> Result<FrontendEvent, String> {
    match runtime.dispatch_local_request(peer_pid, request).await {
        Ok(FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. }) => Err(message),
        Ok(event) => Ok(event),
        Err(status) => Err(status.message().to_owned()),
    }
}

fn dispatch_state_from_event(event: FrontendEvent) -> Result<DispatchStateResult, Box<Status>> {
    match event {
        FrontendEvent::DispatchStateResult {
            paused,
            paused_since_epoch_s,
            reviews_exempt,
            reason,
            scope,
            origin,
        } => Ok(DispatchStateResult {
            paused,
            paused_since_epoch_s,
            reviews_exempt,
            reason,
            scope,
            origin,
        }),
        other => Err(unexpected("GetDispatchState", &other)),
    }
}

fn automation_state_from_event(event: FrontendEvent) -> Result<AutomationStateResult, Box<Status>> {
    match event {
        FrontendEvent::AutomationStateResult {
            paused,
            paused_since_epoch_s,
            reason,
        } => Ok(AutomationStateResult {
            paused,
            paused_since_epoch_s,
            reason,
        }),
        other => Err(unexpected("GetAutomationState", &other)),
    }
}

pub(crate) async fn get_dispatch_state(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::GetDispatchStateRequest>,
) -> Result<Response<proto::GetDispatchStateResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let dispatch_state =
        dispatch_state_from_event(dispatch(runtime, peer_pid, FrontendRequest::GetDispatchState).await?)?;
    let automation =
        automation_state_from_event(dispatch(runtime, peer_pid, FrontendRequest::GetAutomationState).await?)?;
    let (spawn_failure_streaks, issues) = match dispatch(runtime, peer_pid, FrontendRequest::GetEngineHealth).await? {
        FrontendEvent::EngineHealthResult { report } => (report.spawn_failure_streaks, report.issues),
        other => return Err(unexpected("GetEngineHealth", &other)),
    };
    let (focus, focus_error) = match best_effort(runtime, peer_pid, FrontendRequest::GetDispatchFocus).await {
        Ok(FrontendEvent::DispatchFocusResult { focus }) => (Some(focus), None),
        Ok(other) => (None, Some(format!("unexpected focus response: {other:?}"))),
        Err(message) => (None, Some(message)),
    };
    let (coordinators, coordinators_error) =
        match best_effort(runtime, peer_pid, FrontendRequest::GetEnginePoolConfig).await {
            Ok(FrontendEvent::EnginePoolConfig { coordinators, .. }) => (coordinators, None),
            Ok(other) => (None, Some(format!("unexpected coordinators response: {other:?}"))),
            Err(message) => (None, Some(message)),
        };
    Ok(Response::new(dispatch_snapshot_to_proto(&DispatchSnapshot {
        dispatch: dispatch_state,
        automation,
        spawn_failure_streaks,
        issues,
        focus,
        focus_error,
        coordinators,
        coordinators_error,
    })))
}

pub(crate) async fn set_dispatch_paused(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetDispatchPausedRequest>,
) -> Result<Response<proto::DispatchPauseState>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let scope = optional_dispatch_pause_scope_from_proto(body.scope).map_err(convert_status)?;
    let event = dispatch(
        runtime,
        peer_pid,
        FrontendRequest::SetDispatchPaused {
            paused: body.paused,
            reason: body.reason,
            scope,
        },
    )
    .await?;
    Ok(Response::new(dispatch_state_to_proto(&dispatch_state_from_event(
        event,
    )?)))
}

pub(crate) async fn set_automation_paused(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetAutomationPausedRequest>,
) -> Result<Response<proto::AutomationPauseState>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let event = dispatch(
        runtime,
        peer_pid,
        FrontendRequest::SetAutomationPaused {
            paused: body.paused,
            reason: body.reason,
        },
    )
    .await?;
    Ok(Response::new(automation_state_to_proto(&automation_state_from_event(
        event,
    )?)))
}

pub(crate) async fn update_dispatch_focus(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::UpdateDispatchFocusRequest>,
) -> Result<Response<proto::DispatchFocusState>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let action = dispatch_focus_action_from_proto(body.action).map_err(convert_status)?;
    let event = dispatch(
        runtime,
        peer_pid,
        FrontendRequest::UpdateDispatchFocus {
            action,
            targets: body.targets,
        },
    )
    .await?;
    match event {
        FrontendEvent::DispatchFocusResult { focus } => Ok(Response::new(dispatch_focus_state_to_proto(&focus))),
        other => Err(unexpected("UpdateDispatchFocus", &other)),
    }
}

pub(crate) async fn set_dispatch_concurrency(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetDispatchConcurrencyRequest>,
) -> Result<Response<proto::SetDispatchConcurrencyResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let frontend = match body.limit {
        None => FrontendRequest::GetDispatchConcurrency,
        Some(limit) => FrontendRequest::SetDispatchConcurrency {
            limit: usize::try_from(limit).map_err(|_| Box::new(Status::invalid_argument("limit out of range")))?,
        },
    };
    match dispatch(runtime, peer_pid, frontend).await? {
        FrontendEvent::DispatchConcurrencyResult {
            limit,
            max,
            clamped_from,
        } => Ok(Response::new(dispatch_concurrency_to_proto(
            &DispatchConcurrencyResult {
                limit,
                max,
                clamped_from,
            },
        ))),
        other => Err(unexpected("SetDispatchConcurrency", &other)),
    }
}

pub(crate) async fn get_conditions(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::GetConditionsRequest>,
) -> Result<Response<proto::GetConditionsResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    match dispatch(runtime, peer_pid, FrontendRequest::GetConditions).await? {
        FrontendEvent::ConditionsResult { enabled, conditions } => Ok(Response::new(proto::GetConditionsResponse {
            enabled,
            conditions: conditions.iter().map(engine_condition_to_proto).collect(),
        })),
        other => Err(unexpected("GetConditions", &other)),
    }
}

pub(crate) async fn get_stuck_report(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::GetStuckReportRequest>,
) -> Result<Response<proto::GetStuckReportResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::GetStuckReport {
            minimum_age_secs: body.minimum_age_secs,
            entered_since_epoch_s: body.entered_since_epoch_s,
        },
    )
    .await?
    {
        FrontendEvent::StuckReport { report } => Ok(Response::new(proto::GetStuckReportResponse {
            report: Some(stuck_report_to_proto(&report)),
        })),
        other => Err(unexpected("GetStuckReport", &other)),
    }
}

pub(crate) async fn set_setting(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetSettingRequest>,
) -> Result<Response<proto::SetSettingResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::SetSetting {
            key: body.key,
            enabled: body.enabled,
            value: body.value,
            int_value: body.int_value,
        },
    )
    .await?
    {
        FrontendEvent::SettingSet {
            key,
            enabled,
            value,
            int_value,
            coordinators,
        } => Ok(Response::new(setting_set_to_proto(&SettingSet {
            key,
            enabled,
            value,
            int_value,
            coordinators,
        }))),
        other => Err(unexpected("SetSetting", &other)),
    }
}
