//! Routing diagnostics from engine-owned storage; no provider probes or writes.

use super::*;

pub async fn handle(ctx: Dispatch, request: FrontendRequest) {
    match report(&ctx.work_db, request) {
        Ok(event) => send_response(&ctx.sink, &ctx.request_id, event),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, error),
    }
}

fn report(db: &WorkDb, request: FrontendRequest) -> anyhow::Result<FrontendEvent> {
    Ok(match request {
        FrontendRequest::ListRouteDecisions { filter } => {
            anyhow::ensure!(
                !matches!((filter.since_epoch_s, filter.until_epoch_s), (Some(since), Some(until)) if since > until),
                "route decision time range must have since <= until"
            );
            FrontendEvent::RouteDecisions {
                decisions: db.list_route_decisions(&filter)?,
            }
        }
        FrontendRequest::GetExecutionRouteDecisions { execution_id } => {
            db.get_execution(&execution_id)?;
            FrontendEvent::ExecutionRouteDecisions {
                decisions: db.list_route_decisions_for_execution(&execution_id)?,
                execution_id,
            }
        }
        FrontendRequest::GetRouterState => FrontendEvent::RouterState {
            report: boss_engine_router_fleet::load_router_state(db, boss_engine_utils::epoch_time::now_epoch_secs())?,
        },
        _ => unreachable!("routing handler only receives routing requests"),
    })
}

#[cfg(test)]
mod tests;
