//! Reviewer-only actions for durable answer proposals.

use super::*;

pub(in crate::app) async fn handle_comments_approve_edit(ctx: Dispatch, req: rpc::CommentsApproveEdit) {
    let rpc::CommentsApproveEdit { entry_id, instruction } = req;
    handle_comments_proposed_edit(ctx, entry_id, instruction, true).await;
}

pub(in crate::app) async fn handle_comments_dismiss_edit(ctx: Dispatch, req: rpc::CommentsDismissEdit) {
    let rpc::CommentsDismissEdit { entry_id } = req;
    handle_comments_proposed_edit(ctx, entry_id, None, false).await;
}

async fn handle_comments_proposed_edit(ctx: Dispatch, entry_id: String, instruction: Option<String>, approve: bool) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    if !server_state.authorize_rpc(RpcTier::AppOrBoss, peer_pid) {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkError {
                message: "proposal actions require app or Boss authority".to_owned(),
            },
        );
        return;
    }
    let result = (|| {
        if approve {
            let comment = work_db.comment_for_proposed_edit(&entry_id)?;
            anyhow::ensure!(
                comment.artifact_kind != "pr_doc"
                    || server_state
                        .feature_flags
                        .is_enabled(&crate::flags::DOCUMENT_ANSWER_PROPOSALS),
                "Document proposal approval is temporarily disabled. Try again when it is enabled."
            );
            work_db
                .approve_proposed_edit(
                    &entry_id,
                    instruction,
                    server_state.pr_state_checker.as_ref(),
                    crate::app::process_signals::resolve_status_actor(&server_state, peer_pid),
                )
                .and_then(|outcome| match outcome {
                    ReviseDocOutcome::Created { task_id, .. } | ReviseDocOutcome::AlreadyInFlight { task_id } => {
                        Ok(task_id)
                    }
                    ReviseDocOutcome::PrClosed { reason } | ReviseDocOutcome::NotApplicable { reason } => {
                        anyhow::bail!(reason)
                    }
                    ReviseDocOutcome::NoUnresolvedComments => anyhow::bail!("proposal is no longer actionable"),
                })
                .map(Some)
        } else {
            work_db.dismiss_proposed_edit(&entry_id).map(|_| None)
        }
    })();
    match result {
        Ok(task_id) => {
            if let Some(task_id) = task_id {
                let product_id = work_db
                    .get_work_item(&task_id)
                    .ok()
                    .map(|item| item.product_id().to_owned());
                publish_work_invalidation(
                    &server_state,
                    &session_id,
                    &request_id,
                    product_id
                        .as_deref()
                        .map(|id| vec![work_product_topic(id)])
                        .unwrap_or_default(),
                    "answer_proposal_approved",
                    product_id,
                    vec![task_id],
                )
                .await;
            }
            // The entry id belongs to exactly one comment; use the same read
            // surface as approval rather than trusting a caller-supplied id.
            let comment = work_db.comment_for_proposed_edit(&entry_id);
            respond_comment_invalidation(
                &server_state,
                &session_id,
                &request_id,
                &sink,
                comment,
                "answer_proposal_changed",
            )
            .await;
        }
        Err(err) => {
            if approve {
                match work_db.record_document_approval_failed(&entry_id, &format!("{err:#}")) {
                    Ok(Some(comment)) => {
                        publish_comment_invalidation(
                            &server_state,
                            &session_id,
                            &request_id,
                            &comment.artifact_kind,
                            &comment.artifact_id,
                            "answer_proposal_approval_failed",
                        )
                        .await;
                    }
                    Ok(None) => {}
                    Err(record_error) => tracing::warn!(?record_error, "could not persist document approval failure"),
                }
            }
            send_work_error(&sink, &request_id, &err);
        }
    }
}
