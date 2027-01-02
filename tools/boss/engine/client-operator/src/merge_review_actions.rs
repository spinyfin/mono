//! CI job log and retry over the typed operator API.

use std::sync::Arc;

use boss_client_grpc::MethodPolicy;
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_protocol_client_convert::{ci_job_log_to_proto, ci_retry_receipt_to_proto};
use boss_protocol_client_operator::v1 as proto;
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;
use crate::read::{caller_peer_pid, operator_read, operator_request};

pub const POLICIES: &[MethodPolicy] = &[
    operator_read("/boss.client.v1.MergeReviewService/ReadCiJobLog"),
    operator_request("/boss.client.v1.MergeReviewService/RetryCiJob"),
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
