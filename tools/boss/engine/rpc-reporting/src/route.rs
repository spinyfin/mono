//! Routing diagnostics from engine-owned storage; no provider probes or writes.

use super::*;

pub async fn list_decisions(ctx: Dispatch, request: rpc::ListRouteDecisions) -> RpcResult<replies::RouteDecisions> {
    let filter = request.filter;
    anyhow::ensure!(
        !matches!((filter.since_epoch_s, filter.until_epoch_s), (Some(since), Some(until)) if since > until),
        "route decision time range must have since <= until"
    );
    Ok(replies::RouteDecisions {
        decisions: ctx.work_db.list_route_decisions(&filter)?,
    })
}

pub async fn execution_decisions(
    ctx: Dispatch,
    request: rpc::GetExecutionRouteDecisions,
) -> RpcResult<replies::ExecutionRouteDecisions> {
    let execution_id = request.execution_id;
    ctx.work_db.get_execution(&execution_id)?;
    Ok(replies::ExecutionRouteDecisions {
        decisions: ctx.work_db.list_route_decisions_for_execution(&execution_id)?,
        execution_id,
    })
}

pub async fn router_state(ctx: Dispatch, _request: rpc::GetRouterState) -> RpcResult<replies::RouterState> {
    Ok(replies::RouterState {
        report: boss_engine_router_fleet::load_router_state(
            &ctx.work_db,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )?,
    })
}

#[cfg(test)]
mod tests;
