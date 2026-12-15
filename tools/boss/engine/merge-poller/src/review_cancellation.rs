use super::{CompletionRequests, WorkDb};

/// Cancel pending reviews of a PR on its first terminal (`Merged` or
/// `ClosedUnmerged`) observation: live review-guide attempts, single-reviewer
/// `pr_review` executions, and live pre-merge review batches.
///
/// Bound review-guide executions are cancelled (and force-released when a
/// completion handler is wired) so an Astra-high generation does not keep
/// burning tokens after the PR is gone. Unbound queued attempts are cancelled
/// in the same pass. Subsequent terminal observations for the same
/// `(chain_root, pr_url)` are no-ops for review guides so explicit
/// Generate/Retry attempts created after the terminal observation stay live.
pub(crate) async fn stop_live_review_guides(
    work_db: &WorkDb,
    completion_handler: Option<&dyn CompletionRequests>,
    chain_root_id: &str,
    pr_url: &str,
    reason: &str,
) {
    let mut execution_ids =
        match work_db.cancel_live_pr_review_guides_on_first_terminal_observation(chain_root_id, pr_url, reason) {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(
                    chain_root_id,
                    pr_url,
                    ?err,
                    "merge poller: failed to cancel live review-guide attempts",
                );
                Vec::new()
            }
        };
    match work_db.cancel_single_pr_reviews_for_chain(chain_root_id, pr_url, reason) {
        Ok(ids) => execution_ids.extend(ids),
        Err(err) => tracing::warn!(
            chain_root_id,
            pr_url,
            ?err,
            "merge poller: failed to cancel pending single-reviewer PR reviews",
        ),
    }
    // Batch members are retired (and their panes torn down by the terminal
    // event) in the same transaction that fails the batch.
    match work_db.fail_pre_merge_review_batches_for_ended_pr(chain_root_id, pr_url) {
        Ok(batch_ids) if !batch_ids.is_empty() => tracing::info!(
            chain_root_id,
            pr_url,
            reason,
            batches = batch_ids.len(),
            "merge poller: failed pre-merge review batches of an ended PR",
        ),
        Ok(_) => {}
        Err(err) => tracing::warn!(
            chain_root_id,
            pr_url,
            ?err,
            "merge poller: failed to fail pre-merge review batches of an ended PR",
        ),
    }
    let Some(handler) = completion_handler else {
        return;
    };
    for execution_id in execution_ids {
        handler.force_release(&execution_id).await;
    }
}
