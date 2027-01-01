//! Caller attribution and dispatch wiring for the focused capture subsystem.
use super::*;
use boss_engine_capture::CaptureCaller;
pub(crate) use boss_engine_capture::CaptureReply;
pub(crate) use boss_engine_capture::CaptureService;
#[cfg(test)]
pub(crate) use boss_engine_capture::fake::FakeCapture;
pub use boss_engine_capture::{CaptureRuntime, CaptureSubmitSpec, CaptureTransportError};
use boss_metrics::Registry;
use boss_protocol::{CaptureRefusal, CaptureRefusalCode};

boss_metrics::register_counter!(
    CAPTURE_SUBMITTED,
    "capture.submitted",
    "CaptureSubmit admitted a remote capture job.",
);
boss_metrics::register_counter!(
    CAPTURE_REPLAYED,
    "capture.replayed",
    "CaptureSubmit returned an existing job for the same request id.",
);
boss_metrics::register_counter!(CAPTURE_REFUSED, "capture.refused", "A capture request was refused.",);
boss_metrics::register_counter!(
    CAPTURE_LOCAL_FALLBACK,
    "capture.local_fallback_authorized",
    "CaptureSubmit authorized a local fallback after remote unavailability.",
);

pub fn register_metrics(registry: &Registry) {
    registry.register_counter(&CAPTURE_SUBMITTED);
    registry.register_counter(&CAPTURE_REPLAYED);
    registry.register_counter(&CAPTURE_REFUSED);
    registry.register_counter(&CAPTURE_LOCAL_FALLBACK);
}

fn attribute(ctx: &Dispatch, run_id: &str) -> Result<CaptureCaller, CaptureRefusal> {
    let caller =
        proposals::attribute_caller(&ctx.server_state, &ctx.work_db, ctx.peer_pid, run_id).map_err(|_error| {
            refusal(
                CaptureRefusalCode::Unauthorized,
                "capture caller could not be authenticated",
            )
        })?;
    let execution = ctx.work_db.get_execution(&caller.execution_id).map_err(|err| {
        tracing::warn!(error = %err, "capture caller lookup failed");
        refusal(
            CaptureRefusalCode::Unauthorized,
            "capture caller could not be authenticated",
        )
    })?;
    let workspace = execution
        .workspace_path
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            refusal(
                CaptureRefusalCode::Confinement,
                "this execution has no workspace to confine capture to",
            )
        })?;
    let item = ctx.work_db.get_work_item(&caller.work_item_id).map_err(|err| {
        tracing::warn!(error = %err, "capture caller lookup failed");
        refusal(
            CaptureRefusalCode::Unauthorized,
            "capture caller could not be authenticated",
        )
    })?;
    let product = ctx
        .work_db
        .get_product(item.product_id())
        .ok()
        .flatten()
        .ok_or_else(|| {
            refusal(
                CaptureRefusalCode::Confinement,
                "this work item has no product repository",
            )
        })?;
    let product_slug = boss_engine_capture::canonical_slug(product.repo_remote_url.as_deref().unwrap_or(""))
        .ok_or_else(|| {
            refusal(
                CaptureRefusalCode::Confinement,
                "the product repository is not a GitHub remote",
            )
        })?;
    Ok(CaptureCaller {
        execution_id: caller.execution_id,
        work_item_id: caller.work_item_id,
        workspace,
        product_slug,
    })
}

fn refusal(code: CaptureRefusalCode, message: impl Into<String>) -> CaptureRefusal {
    CaptureRefusal::builder()
        .code(code)
        .fallback_eligible(false)
        .message(message)
        .build()
}

async fn handle(ctx: Dispatch, req: FrontendRequest) {
    let run_id = match &req {
        FrontendRequest::CaptureSubmit { run_id, .. }
        | FrontendRequest::CaptureStatus { run_id, .. }
        | FrontendRequest::CaptureWatch { run_id, .. }
        | FrontendRequest::CancelCapture { run_id, .. }
        | FrontendRequest::CaptureUploadSourceChunk { run_id, .. }
        | FrontendRequest::DownloadCaptureResultChunk { run_id, .. } => run_id,
        _ => unreachable!(),
    };
    let submitting = matches!(req, FrontendRequest::CaptureSubmit { .. });
    let wait_for_reply = matches!(
        req,
        FrontendRequest::CaptureSubmit { .. } | FrontendRequest::CaptureWatch { .. }
    );
    let reply = match attribute(&ctx, run_id) {
        Ok(caller) if wait_for_reply => {
            // A killed CLI must not leave the read loop blocked for the whole
            // capacity wait. Cancellation drops the handler; the capture
            // service releases a reservation only if the router has not
            // journaled the request, and a watch is read-only.
            let cancel_sink = ctx.sink.clone();
            match ctx
                .server_state
                .capture
                .handle_reply_with_cancel(&caller, req, cancel_sink.closed())
                .await
            {
                Some(reply) => reply,
                None => {
                    tracing::debug!(request_id = %ctx.request_id, "capture wait cancelled with its caller");
                    return;
                }
            }
        }
        Ok(caller) => ctx.server_state.capture.handle_reply(&caller, req).await,
        Err(refusal) => CaptureReply {
            event: FrontendEvent::CaptureRefused { refusal },
            replayed: false,
        },
    };
    match &reply.event {
        FrontendEvent::CaptureRefused { .. } => CAPTURE_REFUSED.inc(&ctx.server_state.metrics),
        FrontendEvent::CaptureLocalFallbackAuthorized { .. } => CAPTURE_LOCAL_FALLBACK.inc(&ctx.server_state.metrics),
        FrontendEvent::CaptureJob { .. } if submitting && reply.replayed => {
            CAPTURE_REPLAYED.inc(&ctx.server_state.metrics)
        }
        FrontendEvent::CaptureJob { .. } if submitting => CAPTURE_SUBMITTED.inc(&ctx.server_state.metrics),
        _ => {}
    }
    send_response(&ctx.sink, &ctx.request_id, reply.event);
}

pub(super) async fn handle_capture_submit(ctx: Dispatch, req: rpc::CaptureSubmit) {
    handle(ctx, req.into()).await;
}
pub(super) async fn handle_capture_status(ctx: Dispatch, req: rpc::CaptureStatus) {
    handle(ctx, req.into()).await;
}
pub(super) async fn handle_capture_watch(ctx: Dispatch, req: rpc::CaptureWatch) {
    handle(ctx, req.into()).await;
}
pub(super) async fn handle_cancel_capture(ctx: Dispatch, req: rpc::CancelCapture) {
    handle(ctx, req.into()).await;
}
pub(super) async fn handle_capture_upload_source_chunk(ctx: Dispatch, req: rpc::CaptureUploadSourceChunk) {
    handle(ctx, req.into()).await;
}
pub(super) async fn handle_download_capture_result_chunk(ctx: Dispatch, req: rpc::DownloadCaptureResultChunk) {
    handle(ctx, req.into()).await;
}
