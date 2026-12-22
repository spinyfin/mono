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
use boss_github::pr_url::pr_number_from_url;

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
    /// of the branch. A direct read of the current PR head is next, then the
    /// published branch's remote head via git (`ls-remote`), each bounded by
    /// [`super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET`].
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
        match tokio::time::timeout(budget, self.fetch_pr_head_after(execution, pr_url)).await {
            Ok(Some(head)) => return Some(head),
            Ok(None) => {}
            Err(_) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    budget_secs = budget.as_secs(),
                    "revision delivery: the direct read of the pull request's head did not answer in time",
                );
            }
        }
        // A stored publication head may precede another push by this worker.
        // Only this delivery's observations can identify its review hold.
        self.remote_published_head(execution, pr_url).await
    }

    /// GitHub PR-record reads failed; ask git for the published branch tip.
    /// Needs the PR's head-branch name from GitHub, then `ls-remote`.
    async fn remote_published_head(&self, execution: &crate::work::WorkExecution, pr_url: &str) -> Option<String> {
        let repo_slug = match parse_repo_slug(&execution.repo_remote_url) {
            Ok(slug) => slug,
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    ?err,
                    "revision delivery: cannot parse repo slug for remote-head fallback",
                );
                return None;
            }
        };
        let Some(pr_number) = pr_number_from_url(pr_url) else {
            tracing::warn!(
                execution_id = %execution.id,
                pr_url,
                "revision delivery: cannot parse PR number for remote-head fallback",
            );
            return None;
        };
        let budget = super::run_done_declaration::DECLARED_DELIVERY_NETWORK_BUDGET;
        let branch =
            match tokio::time::timeout(budget, self.branch_verifier.fetch_pr_head_ref(&repo_slug, pr_number)).await {
                Ok(Ok(branch)) => {
                    let branch = branch.trim().to_owned();
                    if branch.is_empty() {
                        tracing::warn!(
                            execution_id = %execution.id,
                            pr_url,
                            "revision delivery: PR head-ref name was empty; cannot read the remote head",
                        );
                        return None;
                    }
                    branch
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        pr_url,
                        ?err,
                        "revision delivery: PR head-ref name could not be read; cannot fall back to git",
                    );
                    return None;
                }
                Err(_) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        pr_url,
                        budget_secs = budget.as_secs(),
                        "revision delivery: PR head-ref name read timed out; cannot fall back to git",
                    );
                    return None;
                }
            };
        match tokio::time::timeout(
            budget,
            self.branch_verifier
                .fetch_remote_head(&execution.repo_remote_url, &branch),
        )
        .await
        {
            Ok(Ok(head)) => {
                let head = nonempty_commit(Some(head));
                if let Some(ref head) = head {
                    tracing::info!(
                        execution_id = %execution.id,
                        pr_url,
                        branch = %branch,
                        head = %head,
                        "revision delivery: using the published branch's remote head after GitHub PR-head reads failed",
                    );
                }
                head
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    branch = %branch,
                    ?err,
                    "revision delivery: published-branch remote head could not be read",
                );
                None
            }
            Err(_) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    branch = %branch,
                    budget_secs = budget.as_secs(),
                    "revision delivery: published-branch remote head read timed out",
                );
                None
            }
        }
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
             could not be read: GitHub's mergeability answer carried no head, the direct read of the head \
             failed or timed out, and the published branch's remote head could not be read either. A finished \
             revision is held for the review of one specific head, so without it nothing could release the \
             hold. The run has ended and its slot and lease are released. Check that the pull request can be \
             read (`gh pr view {pr_url} --json headRefOid`) and that `git ls-remote` can see the PR branch, \
             then start this revision again.",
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
