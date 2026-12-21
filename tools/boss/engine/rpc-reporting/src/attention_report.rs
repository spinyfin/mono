//! Read-only attention health report handler (`FrontendRequest::GetAttentionReport`).

use super::*;

pub async fn handle_get_attention_report(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::GetAttentionReport { since_epoch_s } = req else {
        unreachable!()
    };
    match ctx.work_db.attention_report(since_epoch_s) {
        Ok(report) => send_response(&ctx.sink, &ctx.request_id, FrontendEvent::AttentionReport { report }),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, error),
    }
}
