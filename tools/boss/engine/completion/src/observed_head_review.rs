//! Reconcile an open PR whose observed head outlived its last review.

use crate::*;

impl WorkerCompletionHandler {
    pub(crate) async fn reconcile_observed_head_review(
        &self,
        root: &str,
        pr_url: &str,
        head: &str,
        observed_generation: Option<i64>,
    ) {
        if let Err(error) = self
            .admit_observed_head_review(root, pr_url, head, observed_generation)
            .await
        {
            // Every open-PR probe retries this check, including after restart.
            // No skip or successful admission is recorded on a failed read.
            tracing::warn!(
                root,
                pr_url,
                head,
                ?error,
                "could not reconcile review of moved PR head"
            );
        }
    }

    async fn admit_observed_head_review(
        &self,
        root: &str,
        pr_url: &str,
        head: &str,
        observed_generation: Option<i64>,
    ) -> anyhow::Result<()> {
        self.work_db
            .supersede_review_batches_for_head_at_generation(root, pr_url, head, observed_generation)?;
        if self
            .work_db
            .moved_head_review_candidate(root, pr_url, head, self.enable_revision_triggered_reviews)?
            .is_none()
        {
            return Ok(());
        }
        let repo = self.work_db.resolve_repo_for_task(root)?.unwrap_or_default();
        let (_, last_reviewed_head) = self.work_db.get_task_review_cycle_state(root)?;
        let merge_request_authorizes = super::run_done_declaration::merge_request_authorizes_review(
            &self.work_db,
            &self.feature_flags,
            root,
            Some(head),
        );
        let reviewed_head = if merge_request_authorizes {
            last_reviewed_head
        } else {
            crate::single_review_pass::skip_baseline(&self.work_db, &self.feature_flags, root, last_reviewed_head)
        };
        // An unreviewed fix head is its own baseline, so comparing it would
        // record it as a no-op push rather than as the skipped review it is.
        let exempt = !merge_request_authorizes
            && crate::single_review_pass::exempts_head(&self.work_db, &self.feature_flags, root, head);
        let baseline = if exempt {
            None
        } else {
            crate::review_skip::clean_skip_baseline(
                self.branch_verifier.as_ref(),
                &repo,
                pr_url,
                boss_work_db::ReviewSkipReason::PureRebase.as_str(),
                reviewed_head.as_deref(),
                Some(head),
            )
            .await
        };
        // Network reads may overlap a new writer or a completion's skip.
        let Some((review_execution, cycle)) =
            self.work_db
                .moved_head_review_candidate(root, pr_url, head, self.enable_revision_triggered_reviews)?
        else {
            return Ok(());
        };
        let merge_request_authorizes = super::run_done_declaration::merge_request_authorizes_review(
            &self.work_db,
            &self.feature_flags,
            root,
            Some(head),
        );
        if let Some(baseline) = baseline {
            crate::review_skip::record_skip(
                &self.work_db,
                self.feature_flags.is_enabled("review_skip_settlement"),
                &review_execution,
                root,
                Some(head),
                boss_work_db::ReviewSkipReason::PureRebase.as_str(),
                Some(&baseline),
            )?;
            self.work_db.release_review_hold(root, None)?;
            if self
                .feature_flags
                .is_enabled(boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG)
            {
                match self.work_db.approve_merge_intent_after_trivial_review_fix_skip(
                    root,
                    pr_url,
                    head,
                    Some(boss_work_db::ReviewSkipReason::PureRebase.as_str()),
                    self.feature_flags
                        .is_enabled(boss_feature_flags::MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG),
                    self.feature_flags
                        .is_enabled(boss_feature_flags::MERGE_INTENT_DELTA_AI_REVIEW_FLAG),
                ) {
                    Ok(true) => {
                        self.publisher.request_pr_reconcile(pr_url).await;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(
                            root,
                            pr_url,
                            head,
                            ?err,
                            "observed_head_review: failed to continue held merge request after pure_rebase skip",
                        );
                    }
                }
            }
        } else if !merge_request_authorizes && (cycle as usize >= self.max_review_cycles || exempt) {
            crate::review_skip::record_skip(
                &self.work_db,
                self.feature_flags.is_enabled("review_skip_settlement"),
                &review_execution,
                root,
                Some(head),
                boss_work_db::ReviewSkipReason::CycleCap.as_str(),
                None,
            )?;
            self.work_db.release_review_hold(root, None)?;
        } else {
            anyhow::ensure!(!repo.is_empty(), "PR owner has no repository");
            let decision = crate::pr_transition::delta_rereview_decision(&self.work_db, root);
            let eligible = || {
                let authorizes = super::run_done_declaration::merge_request_authorizes_review(
                    &self.work_db,
                    &self.feature_flags,
                    root,
                    Some(head),
                );
                self.work_db
                    .moved_head_review_candidate(root, pr_url, head, self.enable_revision_triggered_reviews)
                    .is_ok_and(|candidate| {
                        candidate.is_some_and(|(_, cycle)| authorizes || (cycle as usize) < self.max_review_cycles)
                    })
            };
            let Some(dispatch) = self
                .review_batch_enqueuer
                .enqueue_guarded(
                    &self.work_db,
                    root,
                    &repo,
                    pr_url,
                    self.review_pool_size,
                    boss_observation_contracts::ReviewAdmission {
                        decision,
                        eligible: Some(&eligible),
                    },
                )
                .await?
            else {
                return Ok(());
            };
            if matches!(dispatch, crate::work::ReviewBatchDispatch::AdmissionDeferred) {
                file_admission_deferred_attention(&self.work_db, root, pr_url);
            } else {
                self.publisher.kick_scheduler();
            }
        }
        let item = self.work_db.get_work_item(root)?;
        self.publisher
            .publish_work_item_changed(item.product_id(), root, "moved_head_review_reconciled")
            .await;
        Ok(())
    }
}
