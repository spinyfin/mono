//! Owner-facing RPC handlers for reading and routing non-blocking automated
//! PR review findings into a revision on the open PR or a dependent follow-up
//! after merge.

use super::*;
use boss_protocol::{NonBlockingFindingRouteAction, NonBlockingReviewRoutingRejectionReason};
use boss_work_db::RouteNonBlockingFindingsInput;

#[cfg(test)]
#[path = "non_blocking_review_routing_tests.rs"]
mod tests;

pub(super) async fn handle_get_non_blocking_review_findings(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetNonBlockingReviewFindings {
        work_item_id,
        verdict_id,
    } = req
    else {
        unreachable!()
    };
    let routing_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::NON_BLOCKING_REVIEW_FINDING_ROUTING_FLAG);
    let requested_verdict = verdict_id.clone().unwrap_or_default();
    match work_db.get_non_blocking_review_findings(&work_item_id, verdict_id.as_deref()) {
        Ok(Ok(view)) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::NonBlockingReviewFindingsResult {
                    work_item_id: view.work_item_id,
                    chain_root_id: view.chain_root_id,
                    verdict_id: view.verdict_id,
                    head_sha: view.head_sha,
                    pr_url: view.pr_url,
                    routing_enabled,
                    total_count: view.total_count,
                    routed_count: view.routed_count,
                    remaining_count: view.remaining_count,
                    findings: view.findings,
                    destinations: view.destinations,
                },
            );
        }
        Ok(Err(rejection)) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::NonBlockingReviewFindingsRoutingRejected {
                    work_item_id,
                    verdict_id: requested_verdict,
                    reason: rejection.reason,
                    message: rejection.message,
                },
            );
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub(super) async fn handle_fix_non_blocking_review_findings(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::FixNonBlockingReviewFindings {
        work_item_id,
        verdict_id,
        head_sha,
        finding_ids,
    } = req
    else {
        unreachable!()
    };
    handle_route_non_blocking_review_findings(
        ctx,
        work_item_id,
        verdict_id,
        head_sha,
        finding_ids,
        NonBlockingFindingRouteAction::FixInPr,
        "rpc:fix_non_blocking_review_findings",
    )
    .await;
}

pub(super) async fn handle_follow_up_non_blocking_review_findings(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::FollowUpNonBlockingReviewFindings {
        work_item_id,
        verdict_id,
        head_sha,
        finding_ids,
    } = req
    else {
        unreachable!()
    };
    handle_route_non_blocking_review_findings(
        ctx,
        work_item_id,
        verdict_id,
        head_sha,
        finding_ids,
        NonBlockingFindingRouteAction::FollowUpAfterMerge,
        "rpc:follow_up_non_blocking_review_findings",
    )
    .await;
}

async fn handle_route_non_blocking_review_findings(
    ctx: Dispatch,
    work_item_id: String,
    verdict_id: String,
    head_sha: Option<String>,
    finding_ids: Option<Vec<String>>,
    action: NonBlockingFindingRouteAction,
    rpc_label: &'static str,
) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;

    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::NON_BLOCKING_REVIEW_FINDING_ROUTING_FLAG)
    {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::NonBlockingReviewFindingsRoutingRejected {
                work_item_id,
                verdict_id,
                reason: NonBlockingReviewRoutingRejectionReason::FeatureDisabled,
                message: format!(
                    "Non-blocking review finding routing is currently disabled (`{}` is off).",
                    boss_feature_flags::NON_BLOCKING_REVIEW_FINDING_ROUTING_FLAG
                ),
            },
        );
        return;
    }

    let provenance = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, rpc_label).await;
    let actor = resolve_status_actor(&server_state, peer_pid).to_owned();

    let input = RouteNonBlockingFindingsInput::builder()
        .work_item_id(&work_item_id)
        .verdict_id(&verdict_id)
        .maybe_head_sha(head_sha)
        .maybe_finding_ids(finding_ids)
        .action(action)
        .actor(actor)
        .provenance(provenance)
        .build();

    let db = Arc::clone(&work_db);
    let checker = Arc::clone(&server_state.pr_state_checker);
    let result =
        tokio::task::spawn_blocking(move || db.route_non_blocking_review_findings(input, checker.as_ref())).await;

    match result {
        Ok(Ok(Ok(outcome))) => {
            let mut affected = vec![outcome.chain_root_id.clone()];
            if let Some(ref created_id) = outcome.created_work_item_id {
                affected.push(created_id.clone());
            }
            let reason = match outcome.action {
                NonBlockingFindingRouteAction::FixInPr => "non_blocking_findings_routed_to_revision",
                NonBlockingFindingRouteAction::FollowUpAfterMerge => "non_blocking_findings_routed_to_followup",
            };
            let revision = if outcome.created_work_item_id.is_some() {
                let rev = publish_work_invalidation(
                    &server_state,
                    &session_id,
                    &request_id,
                    vec![work_product_topic(&outcome.product_id)],
                    reason,
                    Some(outcome.product_id.clone()),
                    affected,
                )
                .await;
                server_state.execution_coordinator.kick();
                Some(rev)
            } else {
                None
            };
            let event = FrontendEvent::NonBlockingReviewFindingsRouted {
                work_item_id: outcome.work_item_id,
                chain_root_id: outcome.chain_root_id,
                verdict_id: outcome.verdict_id,
                head_sha: outcome.head_sha,
                action: outcome.action,
                routed_finding_ids: outcome.routed_finding_ids,
                already_routed_finding_ids: outcome.already_routed_finding_ids,
                destinations: outcome.destinations,
                summary: outcome.summary,
            };
            match revision {
                Some(rev) => send_response_with_revision(&sink, &request_id, rev, event),
                None => send_response(&sink, &request_id, event),
            }
        }
        Ok(Ok(Err(rejection))) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::NonBlockingReviewFindingsRoutingRejected {
                    work_item_id,
                    verdict_id,
                    reason: rejection.reason,
                    message: rejection.message,
                },
            );
        }
        Ok(Err(err)) => send_work_error(&sink, &request_id, &err),
        Err(join_err) => send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkError {
                message: format!("routing task failed: {join_err}"),
            },
        ),
    }
}
