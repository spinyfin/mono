//! CI job log/retry, review start, review-driver pair, and merge-click
//! history over the typed operator API.

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::{FrontendEvent, FrontendRequest, rpc};
use boss_protocol_client_convert::review::{
    merge_click_history_filter_from_proto, merge_click_history_report_to_proto, review_drivers_from_proto,
    review_drivers_to_proto, trigger_pr_review_to_proto,
};
use boss_protocol_client_convert::{ConvertError, ci_job_log_to_proto, ci_retry_receipt_to_proto};
use boss_protocol_client_operator::v1 as proto;
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{
    caller_peer_pid, convert_failed, engine_error, gated_policy, operator_read, operator_request, unexpected_event,
};

pub const POLICIES: &[MethodPolicy] = &[
    operator_read("/boss.client.v1.MergeReviewService/ReadCiJobLog"),
    operator_request("/boss.client.v1.MergeReviewService/RetryCiJob"),
    gated_policy("/boss.client.v1.MergeReviewService/TriggerPrReview", false),
    gated_policy("/boss.client.v1.MergeReviewService/GetReviewDrivers", true),
    gated_policy("/boss.client.v1.MergeReviewService/SetReviewDrivers", false),
    gated_policy("/boss.client.v1.MergeReviewService/ListMergeClicks", true),
];

fn unexpected(op: &str, event: &FrontendEvent) -> Box<Status> {
    Box::new(Status::internal(format!("unexpected {op} response: {event:?}")))
}

fn map_ci_event(event: FrontendEvent) -> Result<FrontendEvent, Box<Status>> {
    match event {
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(Box::new(Status::failed_precondition(message)))
        }
        FrontendEvent::GatekeeperRejected { reason, message, .. } => Err(Box::new(Status::failed_precondition(
            format!("refused ({reason:?}): {message}"),
        ))),
        FrontendEvent::GatekeeperSupersededByOperator { event_id } => Err(Box::new(Status::failed_precondition(
            format!("refused: gatekeeper event {event_id} was superseded by human"),
        ))),
        FrontendEvent::WorkerTierDenied { denial } => Err(Box::new(Status::permission_denied(format!(
            "denied ({:?}): {}",
            denial.reason, denial.message
        )))),
        other => Ok(other),
    }
}

async fn dispatch(
    runtime: &Arc<dyn OperatorRuntime>,
    peer_pid: Option<i32>,
    request: FrontendRequest,
) -> Result<FrontendEvent, Box<Status>> {
    map_ci_event(runtime.dispatch_local_request(peer_pid, request).await?)
}

pub(crate) async fn read_ci_job_log(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::ReadCiJobLogRequest>,
) -> Result<Response<proto::ReadCiJobLogResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::ReadCiJobLog {
            run_id: body.run_id,
            pr: body.pr,
            job: body.job,
        },
    )
    .await?
    {
        FrontendEvent::CiJobLog { log } => Ok(Response::new(proto::ReadCiJobLogResponse {
            log: Some(ci_job_log_to_proto(&log)),
        })),
        other => Err(unexpected("ReadCiJobLog", &other)),
    }
}

pub(crate) async fn retry_ci_job(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::RetryCiJobRequest>,
) -> Result<Response<proto::RetryCiJobResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    match dispatch(
        runtime,
        peer_pid,
        FrontendRequest::RetryCiJob {
            pr: body.pr,
            job: body.job,
            reason: body.reason,
        },
    )
    .await?
    {
        FrontendEvent::CiJobRetried { receipt } => Ok(Response::new(proto::RetryCiJobResponse {
            receipt: Some(ci_retry_receipt_to_proto(&receipt)),
        })),
        other => Err(unexpected("RetryCiJob", &other)),
    }
}

pub(crate) async fn trigger_pr_review(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::TriggerPrReviewRequest>,
) -> Result<Response<proto::TriggerPrReviewResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let event = runtime
        .dispatch_local_request(
            peer_pid,
            FrontendRequest::TriggerPrReview {
                pr_number: body.pr_number,
                repo: body.repo,
            },
        )
        .await?;
    match engine_error("engine rejected review start", "engine rejected review start", event)? {
        FrontendEvent::PrReviewTriggered {
            execution,
            work_item_id,
            pr_url,
            batch_id,
            batch_generation,
            batch_execution_ids,
            already_active,
        } => Ok(Response::new(trigger_pr_review_to_proto(
            &rpc::replies::PrReviewTriggered {
                execution,
                work_item_id,
                pr_url,
                batch_id,
                batch_generation,
                batch_execution_ids,
                already_active,
            },
        ))),
        other => Err(unexpected_event("trigger PR review", &other)),
    }
}

pub(crate) async fn get_review_drivers(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::GetReviewDriversRequest>,
) -> Result<Response<proto::ReviewDriversResponse>, Box<Status>> {
    review_drivers_response(
        runtime
            .dispatch_local_request(caller_peer_pid(&request), FrontendRequest::GetReviewDrivers)
            .await?,
    )
}

pub(crate) async fn set_review_drivers(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::SetReviewDriversRequest>,
) -> Result<Response<proto::ReviewDriversResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let drivers = review_drivers_from_proto(
        body.drivers
            .ok_or_else(|| convert_failed(ConvertError::MissingField("drivers")))?,
    )
    .map_err(convert_failed)?;
    review_drivers_response(
        runtime
            .dispatch_local_request(peer_pid, FrontendRequest::SetReviewDrivers { drivers })
            .await?,
    )
}

pub(crate) async fn list_merge_clicks(
    runtime: &Arc<dyn OperatorRuntime>,
    request: Request<proto::ListMergeClicksRequest>,
) -> Result<Response<proto::ListMergeClicksResponse>, Box<Status>> {
    let peer_pid = caller_peer_pid(&request);
    let body = request.into_inner();
    let filter = merge_click_history_filter_from_proto(
        body.filter
            .ok_or_else(|| convert_failed(ConvertError::MissingField("filter")))?,
    );
    let event = runtime
        .dispatch_local_request(peer_pid, FrontendRequest::GetMergeClickHistory { filter })
        .await?;
    match event {
        FrontendEvent::MergeClickHistory { report } => Ok(Response::new(proto::ListMergeClicksResponse {
            report: Some(merge_click_history_report_to_proto(&report)),
        })),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(Box::new(Status::failed_precondition(message)))
        }
        other => Err(unexpected_event("merge click history", &other)),
    }
}

fn review_drivers_response(event: FrontendEvent) -> Result<Response<proto::ReviewDriversResponse>, Box<Status>> {
    match engine_error("review drivers request failed", "review drivers request failed", event)? {
        FrontendEvent::ReviewDriversResult { current, eligible } => Ok(Response::new(proto::ReviewDriversResponse {
            current: Some(review_drivers_to_proto(&current)),
            eligible,
        })),
        other => Err(unexpected_event("review drivers", &other)),
    }
}
