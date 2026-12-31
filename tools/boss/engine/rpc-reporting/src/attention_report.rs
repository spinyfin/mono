//! Read-only attention health report handler (`FrontendRequest::GetAttentionReport`).

use super::*;

pub async fn handle_get_attention_report(
    ctx: Dispatch,
    req: rpc::GetAttentionReport,
) -> RpcResult<replies::AttentionReport> {
    let rpc::GetAttentionReport { since_epoch_s } = req;
    let report = ctx.work_db.attention_report(since_epoch_s)?;
    Ok(replies::AttentionReport { report })
}
