//! Exact app identity is required to confirm: ancestry is insufficient because
//! the coordinator and workers can also be descendants of the app.
use super::*;
use boss_work_db::CriticalJustification;

fn allowed(agent: bool, coordinator: bool, app_pid: Option<i32>, peer_pid: Option<i32>, request: bool) -> bool {
    !agent
        && if request {
            coordinator
        } else {
            !coordinator && app_pid.is_some() && app_pid == peer_pid
        }
}

fn justification<'a>(
    ask: Option<&'a str>,
    reason: Option<&'a str>,
    suggestions: bool,
) -> anyhow::Result<CriticalJustification<'a>> {
    match (ask, reason) {
        (Some(ask), None) => Ok(CriticalJustification::HumanAsk(ask)),
        (None, Some(reason)) if suggestions => Ok(CriticalJustification::CoordinatorReason(reason)),
        (None, Some(_)) => anyhow::bail!(
            "coordinator suggestions are off (`coordinator_critical_suggestions`); provide the human's verbatim ask"
        ),
        _ => anyhow::bail!("provide exactly one of the human's verbatim ask or a reason"),
    }
}

pub(super) async fn handle_request(ctx: Dispatch, req: rpc::RequestCriticalPriority) {
    handle_inner(ctx, CriticalOp::Request(req)).await;
}

pub(super) async fn handle_list(ctx: Dispatch, req: rpc::ListCriticalPriorityRequests) {
    let _ = req;
    handle_inner(ctx, CriticalOp::List).await;
}

pub(super) async fn handle_resolve(ctx: Dispatch, req: rpc::ResolveCriticalPriorityRequest) {
    handle_inner(ctx, CriticalOp::Resolve(req)).await;
}

enum CriticalOp {
    Request(rpc::RequestCriticalPriority),
    List,
    Resolve(rpc::ResolveCriticalPriorityRequest),
}

async fn handle_inner(ctx: Dispatch, op: CriticalOp) {
    let state = &ctx.server_state;
    let request = matches!(op, CriticalOp::Request(_));
    let actor = resolve_status_actor(state, ctx.peer_pid);
    // The background coordinator has no human words to quote: it may only
    // suggest, and only with a reason of its own.
    let suggests = matches!(&op, CriticalOp::Request(req) if req.ask.is_none() && req.reason.is_some());
    let background = actor == boss_protocol::StatusActor::BgCoordinator.as_str();
    if !allowed(
        state.classify_peer(ctx.peer_pid).is_agent(),
        actor == boss_protocol::LAST_STATUS_ACTOR_BOSS || (background && suggests),
        state.current_app_pid(),
        ctx.peer_pid,
        request,
    ) {
        send_work_error(
            &ctx.sink,
            &ctx.request_id,
            anyhow::anyhow!(
                "critical-priority requests require the coordinator; listing and confirmation require the Boss app itself; workers are always refused"
            ),
        );
        return;
    }
    let result = match op {
        CriticalOp::Request(rpc::RequestCriticalPriority { ids, ask, reason }) => {
            let suggestions = state
                .feature_flags
                .is_enabled(&crate::flags::COORDINATOR_CRITICAL_SUGGESTIONS);
            let why = match justification(ask.as_deref(), reason.as_deref(), suggestions) {
                Ok(why) => why,
                Err(err) => {
                    send_work_error(&ctx.sink, &ctx.request_id, &err);
                    return;
                }
            };
            let mut resolved = Vec::new();
            for id in ids {
                match state.resolve_work_item_id(&id).await {
                    Ok(id) => resolved.push(id),
                    Err(err) => {
                        send_work_error(&ctx.sink, &ctx.request_id, &err);
                        return;
                    }
                }
            }
            let request_result = if background {
                let binding = state
                    .background
                    .bg_coordinator_event
                    .lock()
                    .expect("background event mutex poisoned")
                    .clone();
                match binding {
                    Some(binding) => ctx.work_db.request_critical_for_event(&binding, &resolved, why),
                    None => Err(anyhow::anyhow!("No evaluating turn is bound.")),
                }
            } else {
                ctx.work_db.request_critical(&resolved, why)
            };
            request_result.map(|id| FrontendEvent::CriticalPriorityRequested { id })
        }
        CriticalOp::List => ctx
            .work_db
            .list_critical_requests()
            .map(|requests| FrontendEvent::CriticalPriorityRequests { requests }),
        CriticalOp::Resolve(rpc::ResolveCriticalPriorityRequest { id, confirm }) => {
            match ctx.work_db.resolve_critical_request(&id, confirm) {
                Ok(changed) => {
                    for item_id in changed {
                        if let Ok(item) = ctx.work_db.get_work_item(&item_id) {
                            let product = item.product_id().to_owned();
                            publish_work_invalidation(
                                state,
                                &ctx.session_id,
                                &ctx.request_id,
                                vec![work_product_topic(&product)],
                                "critical_priority_confirmed",
                                Some(product),
                                vec![item_id],
                            )
                            .await;
                        }
                    }
                    Ok(FrontendEvent::CriticalPriorityResolved { id })
                }
                Err(err) => Err(err),
            }
        }
    };
    match result {
        Ok(event) => send_response(&ctx.sink, &ctx.request_id, event),
        Err(err) => send_work_error(&ctx.sink, &ctx.request_id, &err),
    }
}

#[cfg(test)]
mod tests {
    use super::{CriticalJustification, allowed, justification};

    #[test]
    fn exactly_one_justification_and_the_switch_gates_only_reasons() {
        assert!(matches!(
            justification(Some("please"), None, false),
            Ok(CriticalJustification::HumanAsk("please"))
        ));
        assert!(matches!(
            justification(None, Some("main is failing"), true),
            Ok(CriticalJustification::CoordinatorReason("main is failing"))
        ));
        assert!(justification(None, Some("main is failing"), false).is_err());
        assert!(justification(Some("please"), Some("main is failing"), true).is_err());
        assert!(justification(None, None, true).is_err());
    }

    #[test]
    fn only_coordinator_can_request_and_only_exact_app_can_confirm() {
        assert!(allowed(false, true, Some(10), Some(20), true));
        assert!(allowed(false, false, Some(10), Some(10), false));
        assert!(!allowed(false, true, Some(10), Some(20), false));
        assert!(!allowed(false, true, Some(10), Some(10), false));
        assert!(!allowed(false, false, Some(10), Some(30), true));
        assert!(!allowed(false, false, None, None, false));
        assert!(!allowed(false, false, Some(10), None, false));
        for request in [true, false] {
            assert!(!allowed(true, true, Some(10), Some(10), request));
        }
    }
}
