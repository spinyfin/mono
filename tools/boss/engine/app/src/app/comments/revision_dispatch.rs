//! Automatic and explicit revision dispatch for `revision`-classified
//! document comments, plus durable failure recording so a failed revision
//! never masquerades as accepted.

use super::*;
use boss_work_db::WriteAttribution;

/// Automatically create a revision for a single `revision`-classified document
/// comment (scoped to `comment.id` so pre-existing stuck/failed comments on
/// the same document are never started automatically).
///
/// Review-guide comments (`artifact_kind == "pr_review_guide"`) intentionally
/// accumulate for the reviewer's explicit **Revise PR** batch gesture and are
/// skipped here. Every other artifact kind (`pr_doc`, `work_item`) attempts
/// revision creation immediately and records `revise_error` on the comment row
/// if no revision can be created for any reason.
pub(super) async fn dispatch_auto_comment_revision(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    session_id: &str,
    request_id: &str,
    comment: &WorkComment,
    actor: &str,
) {
    if comment.artifact_kind == "pr_review_guide" {
        return;
    }
    if !server_state
        .feature_flags
        .is_enabled(&crate::flags::AUTO_COMMENT_REVISION)
    {
        tracing::debug!(
            comment_id = %comment.id,
            artifact_kind = %comment.artifact_kind,
            artifact_id = %comment.artifact_id,
            "auto_comment_revision disabled; leaving comment waiting for explicit Revise",
        );
        return;
    }
    let input = boss_work_db::ReviseDocInput {
        artifact_kind: comment.artifact_kind.clone(),
        artifact_id: comment.artifact_id.clone(),
        comment_ids: Some(vec![comment.id.clone()]),
    };
    let _ = execute_revise_doc_and_record(server_state, work_db, session_id, request_id, input, actor).await;
}

/// Shared execution + invalidation + failure-recording path for both automatic
/// single-comment revision creation and the `CommentsReviseDoc` RPC (banner
/// batch and per-comment **Retry**).
async fn execute_revise_doc_and_record(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    session_id: &str,
    request_id: &str,
    input: boss_work_db::ReviseDocInput,
    actor: &str,
) -> Result<(ReviseDocOutcome, u64)> {
    let target = input.clone();

    match work_db.revise_doc_with_attribution(
        input,
        server_state.pr_state_checker.as_ref(),
        WriteAttribution {
            actor,
            provenance: None,
        },
    ) {
        Ok(outcome) => {
            let revision = match outcome {
                ReviseDocOutcome::Created { ref task_id, .. } => {
                    let product_id = work_db
                        .get_work_item(task_id)
                        .ok()
                        .map(|item| item.product_id().to_string());
                    let work_revision = publish_work_invalidation(
                        server_state,
                        session_id,
                        request_id,
                        product_id
                            .as_deref()
                            .map(|id| vec![work_product_topic(id)])
                            .unwrap_or_default(),
                        "doc_comment_revise_created",
                        product_id,
                        vec![task_id.clone()],
                    )
                    .await;
                    let comment_revision = publish_comment_invalidation(
                        server_state,
                        session_id,
                        request_id,
                        &target.artifact_kind,
                        &target.artifact_id,
                        "comment_revise_doc",
                    )
                    .await;
                    comment_revision.max(work_revision)
                }
                ReviseDocOutcome::NotApplicable { ref reason } | ReviseDocOutcome::PrClosed { ref reason } => {
                    record_revise_failure_and_publish(server_state, work_db, session_id, request_id, &target, reason)
                        .await
                }
                ReviseDocOutcome::NoUnresolvedComments | ReviseDocOutcome::AlreadyInFlight { .. } => {
                    server_state.current_work_revision()
                }
            };
            Ok((outcome, revision))
        }
        Err(err) => {
            let reason = format!("{err:#}");
            let _ = record_revise_failure_and_publish(server_state, work_db, session_id, request_id, &target, &reason)
                .await;
            Err(err)
        }
    }
}

async fn record_revise_failure_and_publish(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    session_id: &str,
    request_id: &str,
    target: &boss_work_db::ReviseDocInput,
    reason: &str,
) -> u64 {
    match work_db.record_comment_revise_failed(
        &target.artifact_kind,
        &target.artifact_id,
        target.comment_ids.as_deref(),
        reason,
    ) {
        Ok(updated_ids) if !updated_ids.is_empty() => {
            publish_comment_invalidation(
                server_state,
                session_id,
                request_id,
                &target.artifact_kind,
                &target.artifact_id,
                "comment_revise_failed",
            )
            .await
        }
        Ok(_) => server_state.current_work_revision(),
        Err(record_err) => {
            tracing::warn!(
                artifact_kind = %target.artifact_kind,
                artifact_id = %target.artifact_id,
                err = %record_err,
                "comments_revise_doc: failed to persist per-comment revision creation failure",
            );
            server_state.current_work_revision()
        }
    }
}

/// Batch-address every unaddressed `revision` comment (or a specific subset
/// when `input.comment_ids` is supplied, such as per-comment **Retry**) on a
/// design/investigation-owned `pr_doc` artifact or a `pr_review_guide` series.
pub(in crate::app) async fn handle_comments_revise_doc(ctx: Dispatch, req: rpc::CommentsReviseDoc) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::CommentsReviseDoc { mut input } = req;
    if !server_state.authorize_rpc(RpcTier::AppOrBoss, peer_pid) {
        tracing::warn!(
            peer_pid = ?peer_pid,
            artifact_id = %input.artifact_id,
            "comments_revise_doc rejected: caller not in app/Boss subtree",
        );
        send_response(
            &sink,
            &request_id,
            FrontendEvent::Error {
                message: "comments_revise_doc requires app or Boss authority".to_owned(),
            },
        );
        return;
    }

    if input.artifact_kind == "pr_doc" {
        match work_db.resolve_pr_doc_artifact_id(&input.artifact_id) {
            Ok(resolved) => input.artifact_id = resolved,
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
                return;
            }
        }
    }

    let actor = crate::app::process_signals::resolve_status_actor(&server_state, peer_pid);
    match execute_revise_doc_and_record(&server_state, &work_db, &session_id, &request_id, input, actor).await {
        Ok((outcome, revision)) => {
            send_response_with_revision(
                &sink,
                &request_id,
                revision,
                FrontendEvent::CommentsReviseDocResult { outcome },
            );
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

/// At engine startup, mark any revision-classified comments that have no task
/// and no recorded failure as needing attention without starting them.
pub(in crate::app) fn flag_interrupted_on_startup(server_state: &Arc<ServerState>) {
    let auto_revise_enabled = server_state
        .feature_flags
        .is_enabled(&crate::flags::AUTO_COMMENT_REVISION);
    if let Err(err) = server_state
        .work_db
        .flag_interrupted_revision_comments_on_startup(auto_revise_enabled)
    {
        tracing::warn!(
            err = %format!("{err:#}"),
            "startup: failed to flag interrupted comment revisions",
        );
    }
}

#[cfg(test)]
mod tests;
