//! The head a finished revision delivered, and the review hold taken on it.
//!
//! A revision whose run delivered is held `active` until the automated review
//! of what it pushed reaches a decision. The hold is released by the review
//! of one specific pull-request head, the one recorded on the revision's
//! finished run. So a completion that takes the hold has to know that head,
//! and has to leave the hold owned by something that will decide it.
//!
//! Every completion that takes a revision's review hold records the head the
//! run finished at before taking it, and settles the hold against the
//! pre-merge batch for that head, so the hold never depends on a later
//! admission call to name its head.
//!
//! - [`WorkerCompletionHandler::delivered_revision_head`] reads the commit
//!   GitHub confirmed for a declared delivery. The Stop / teardown path uses
//!   [`WorkerCompletionHandler::revision_produced_commit`] the same way. On
//!   either path a delivery whose head cannot be read from any source does
//!   not complete: it fails with a named diagnostic
//!   ([`WorkerCompletionHandler::fail_delivery_with_unreadable_head`]),
//!   because a hold with no head is one nothing can release.
//! - [`settle_revision_hold`] records the head a batch was admitted at as the
//!   one the revision is held for, and releases the revision when that batch
//!   has already reached its decision.

use super::*;
use crate::work::ReviewHoldSettlement;

impl WorkerCompletionHandler {
    /// The commit GitHub confirmed this revision run produced.
    ///
    /// A Stop that already recorded the contributed head keeps that commit: a
    /// later snapshot of the branch is someone else's push, not this run.
    /// Otherwise the head GitHub reported while verifying this delivery
    /// mergeable is used. `None` when neither confirmation exists; callers
    /// may then fall back to a direct read of the current PR head.
    pub(super) fn revision_produced_commit(
        &self,
        execution_id: &str,
        pr_url: &str,
        verified_head: Option<String>,
    ) -> Option<String> {
        if let Some(head) = self.already_confirmed_revision_commit(execution_id) {
            return Some(head);
        }
        match nonempty_commit(verified_head) {
            Some(head) => {
                tracing::info!(
                    execution_id,
                    pr_url,
                    head = %head,
                    "revision delivery: using the head GitHub reported when it verified the delivery mergeable",
                );
                Some(head)
            }
            None => None,
        }
    }

    fn already_confirmed_revision_commit(&self, execution_id: &str) -> Option<String> {
        match self.work_db.get_revision_stop_contributed_head(execution_id) {
            Ok(head) => nonempty_commit(head),
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "revision delivery: failed to read the already-confirmed contributed head",
                );
                None
            }
        }
    }

    /// The pull-request head a revision's declared delivery finished at.
    ///
    /// Prefers the commit GitHub already confirmed for this run (the Stop
    /// stamp, or the head in the mergeability answer) over a later snapshot
    /// of the branch. A direct read of the current PR head is last resort,
    /// bounded by [`super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET`].
    /// `None` only when no source has a head.
    pub(super) async fn delivered_revision_head(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        verified_head: Option<String>,
    ) -> Option<String> {
        if let Some(head) = self.revision_produced_commit(&execution.id, pr_url, verified_head) {
            return Some(head);
        }
        let budget = super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET;
        let fresh = match tokio::time::timeout(budget, self.fetch_pr_head_after(execution, pr_url)).await {
            Ok(Some(head)) => Some(head),
            Ok(None) => None,
            Err(_) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    budget_secs = budget.as_secs(),
                    "revision delivery: the direct read of the pull request's head did not answer in time",
                );
                None
            }
        };
        // A prior attempt may have recorded publication before a later gate
        // refused it. Preserve that evidence if today's read fails, while
        // preferring a fresh read when the worker has since pushed again.
        fresh.or_else(|| {
            self.work_db
                .get_execution(&execution.id)
                .ok()
                .and_then(|current| nonempty_commit(current.pr_head_after))
        })
    }

    /// Fail a revision's delivery whose pull-request head cannot be read,
    /// at either completion boundary.
    ///
    /// The run is over either way. What cannot be decided is which review
    /// its push is held for, so completing it would leave the revision
    /// `active` with nothing live and nothing able to release it. It fails
    /// the same way a delivery whose mergeability cannot be verified does
    /// (`conflict_delivery_decision`): the task is blocked as a worker
    /// failure carrying this diagnostic, and an attention item names it.
    pub(super) async fn fail_delivery_with_unreadable_head(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
    ) -> StopOutcome {
        let detail = format!(
            "Execution `{}` finished its run delivering to {pr_url}, but the pull request's head commit \
             could not be read: GitHub's mergeability answer carried no head and the direct read of the head \
             failed or timed out. A finished revision is held for the review of one specific head, so without \
             it nothing could release the hold. The run has ended and its slot and lease are released. Check \
             that the pull request can be read (`gh pr view {pr_url} --json headRefOid`), then start this \
             revision again.",
            execution.id
        );
        if !self
            .finalize_worker_failure(execution, &detail, WorkerFailureBasis::DeliveredWithoutPr)
            .await
        {
            return StopOutcome::DbError;
        }
        if let Err(err) = self
            .file_execution_attention(
                execution,
                RUN_DONE_AUDIT_FLAGGED_ATTENTION_KIND,
                "Revision delivered but the pull request's head could not be read",
                detail.clone(),
            )
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "revision delivery (head unreadable): failed to file attention item",
            );
        }
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            pr_url,
            pr_head_before = execution.pr_head_before.as_deref().unwrap_or("(none recorded)"),
            "revision delivery: the pull request's head could not be read; failed the run with a durable \
             task failure instead of holding the revision for an unknown head",
        );
        StopOutcome::RunDoneDeclaredWithoutDelivery { detail }
    }
}

fn nonempty_commit(head: Option<String>) -> Option<String> {
    head.map(|h| h.trim().to_owned()).filter(|h| !h.is_empty())
}

/// Settle the review hold of the finished revision `revision_id` against
/// `target_sha`, the head a pre-merge batch was admitted at.
///
/// Records that head as the one the revision is held for and, when the batch
/// has already reached its decision, releases the revision (see
/// [`crate::work::WorkDb::settle_revision_review_hold`]). Logs what the hold
/// now rests on, and publishes the board change when the revision moved.
/// Returns `true` when it was released.
///
/// A free function so the declared-delivery post-effects, which hold only the
/// collaborators they cloned, can call it too.
pub(super) async fn settle_revision_hold(
    work_db: &crate::work::WorkDb,
    publisher: &dyn ExecutionPublisher,
    revision_id: &str,
    target_sha: &str,
    source: &'static str,
) -> bool {
    match work_db.settle_revision_review_hold(revision_id, target_sha) {
        Ok(ReviewHoldSettlement::Released { batch_id, batch_status }) => {
            tracing::info!(
                revision_id,
                target_sha,
                batch_id = %batch_id,
                batch_status = %batch_status,
                source,
                "revision review hold: the review of this head had already reached its decision; \
                 released the revision to in_review",
            );
            if let Ok(work_item) = work_db.get_work_item(revision_id) {
                publisher
                    .publish_work_item_changed(work_item.product_id(), revision_id, "reviewer_fallback_advanced")
                    .await;
            }
            publisher.kick_scheduler();
            true
        }
        Ok(ReviewHoldSettlement::AwaitingBatch { batch_id }) => {
            tracing::info!(
                revision_id,
                target_sha,
                batch_id = %batch_id,
                source,
                "revision review hold: held for this head until its review batch reaches a decision",
            );
            false
        }
        Ok(settlement @ (ReviewHoldSettlement::NoBatch | ReviewHoldSettlement::NotHeld)) => {
            tracing::info!(
                revision_id,
                target_sha,
                ?settlement,
                source,
                "revision review hold: nothing to settle against this head",
            );
            false
        }
        Err(err) => {
            tracing::warn!(
                revision_id,
                target_sha,
                source,
                ?err,
                "revision review hold: could not settle the hold; the deferred-admission sweep retries it",
            );
            false
        }
    }
}
