//! Ending a run at delivery, before its PR's CI has finished.
//!
//! The hold itself lives in `boss-engine-work-db` (`ci_continuation`); this is
//! when a delivery takes it, and what completion owes once it is released.

use crate::*;

impl WorkerCompletionHandler {
    /// Whether this delivery to `pr_url` waits for CI outside the run: the run
    /// was opted in while the kill switch is on, or the PR is already waiting.
    /// The second case ignores the switch so a hold is never dropped.
    pub(crate) fn ci_continuation_applies(&self, execution_id: &str, pr_url: &str) -> bool {
        let opted_in = self
            .feature_flags
            .is_enabled(boss_feature_flags::WORKER_CI_CONTINUATION_FLAG)
            && self
                .work_db
                .is_ci_continuation_opted_in(execution_id)
                .inspect_err(|err| tracing::warn!(execution_id, ?err, "ci continuation: opt-in unreadable"))
                .unwrap_or(false);
        opted_in || self.is_waiting_on_ci(pr_url)
    }

    pub(crate) fn is_waiting_on_ci(&self, pr_url: &str) -> bool {
        self.work_db
            .ci_continuation_holds_pr(pr_url)
            .inspect_err(|err| tracing::warn!(pr_url, ?err, "ci continuation: hold unreadable"))
            .unwrap_or(false)
    }

    /// The accepted head passed its required checks: admit the review the
    /// delivery deferred, close the hold, and capture the review-guide source.
    pub async fn release_ci_continuation(&self, row: &crate::work::CiContinuation) {
        let execution = match self.work_db.get_execution(&row.execution_id) {
            Ok(execution) => execution,
            Err(err) => {
                // The hold stays `satisfied`, so the next pass retries.
                tracing::warn!(execution_id = %row.execution_id, ?err, "ci continuation: run unreadable");
                return;
            }
        };
        crate::run_done_declaration::maybe_enqueue_declared_delivery_reviewer(
            &self.work_db,
            self.publisher.as_ref(),
            self.branch_verifier.as_ref(),
            self.review_batch_enqueuer.as_ref(),
            &self.feature_flags,
            self.max_review_cycles,
            self.min_review_changed_lines,
            self.review_pool_size,
            &execution,
            &row.delivering_item_id,
            &execution.repo_remote_url,
            &row.pr_url,
        )
        .await;
        if let Err(err) = self.work_db.finish_ci_continuation(&row.pr_url) {
            tracing::warn!(pr_url = %row.pr_url, ?err, "ci continuation: failed to close the hold");
            return;
        }
        // When a revision's deferred review is skipped, `maybe_enqueue_declared_delivery_reviewer`
        // releases only `delivering_item_id`, leaving the root card in `active`
        // where `accept_in_tx` demoted it. Release the root card too unless a
        // live review batch owns the cycle.
        if row.work_item_id != row.delivering_item_id
            && !self
                .work_db
                .has_live_pre_merge_review_batch(&row.work_item_id)
                .unwrap_or(true)
            && self.work_db.get_work_item(&row.delivering_item_id).is_ok_and(|item| {
                matches!(
                    item,
                    crate::work::WorkItem::Task(t) | crate::work::WorkItem::Chore(t)
                        if t.status == boss_protocol::TaskStatus::InReview
                )
            })
            && let Err(err) = self.work_db.release_review_hold(&row.work_item_id, None)
        {
            tracing::warn!(
                work_item_id = %row.work_item_id,
                ?err,
                "ci continuation: failed to release review hold on root card"
            );
        }
        self.reconcile_review_guide_source_for_execution(
            &row.execution_id,
            &row.pr_url,
            crate::work::PrSourceCaptureTrigger::Completion,
        );
    }
}
