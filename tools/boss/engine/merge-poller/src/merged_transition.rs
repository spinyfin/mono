use super::*;

/// Run the canonical PR-merged transition and its post-merge cascade.
///
/// Both lifecycle polling and queue-exit handling call this function. Keeping
/// the cascade here — rather than reimplementing the queue-exit half — is what
/// makes a queue exit land the work item exactly like any other observed
/// merge: the work item moves to done, merge intents are retired, CI/review
/// cleanup runs, and post-merge review/doc steps see the same probe.
pub(crate) async fn run(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    completion_handler: Option<&dyn CompletionRequests>,
    host: Option<&dyn SweepHost>,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    outcome: &mut SweepOutcome,
) {
    // A merge into a branch other than the default does not land the work.
    // Match the lifecycle sweep's refusal branch: surface the attention, cancel
    // live review guides, and run none of the post-merge cascade.
    if probe.base_branch_error.is_some() {
        if let Some(open) = open_base_refusals(work_db, candidate)
            && refuse_unlanded_base(work_db, publisher, candidate, probe, &open).await
        {
            stop_live_review_guides(
                work_db,
                completion_handler,
                &candidate.work_item_id,
                &candidate.pr_url,
                crate::work::PrTerminalDisposition::MergedUnlanded,
                "parent PR merged",
            )
            .await;
        }
        return;
    }
    let _ = work_db.clear_ci_merge_rebase(&candidate.work_item_id);
    match work_db.retire_github_merge_intent(&candidate.work_item_id, &candidate.pr_url, "merged") {
        Ok(true) => tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            "merge poller: retired GitHub merge intent after observed merge",
        ),
        Ok(false) => {}
        Err(err) => tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            ?err,
            "merge poller: failed to retire GitHub merge intent after observed merge",
        ),
    }
    end_conflict_deferral(work_db, candidate, crate::work::ConflictDeferralEnd::PrMerged);
    if mark_merged(work_db, publisher, host, candidate, probe).await {
        outcome.merged += 1;
        // Clean up any pending/running ci_remediations rows and emit
        // CiFailureCleared so the macOS kanban clears the "ci failing"
        // badge. Without this, a task that was blocked on CI when its PR
        // merged leaves a pending row that causes the badge to reappear on
        // every app restart / list-refresh.
        ci_watch::on_pr_merged(work_db, publisher, candidate).await;
    }
    // Invalidate any in-flight revision executions whose parent just merged.
    // `block_pending_revisions_on_parent_close` already ran inside
    // `mark_chore_pr_merged`'s transaction; here we force-release their cube
    // leases and mark them terminal so the scheduler does not redispatch.
    stop_active_revision_executions(work_db, publisher, completion_handler, &candidate.work_item_id, outcome).await;
    // Cancel live review guides on the first terminal observation for this
    // PR (including rows that stay `in_review`, such as human-driven rows or
    // merges into a non-default base). Explicit Generate/Retry attempts
    // created after the terminal observation must stay live on later passes.
    stop_live_review_guides(
        work_db,
        completion_handler,
        &candidate.work_item_id,
        &candidate.pr_url,
        crate::work::PrTerminalDisposition::Merged,
        "parent PR merged",
    )
    .await;
    // Deep-production eligibility + merge-SHA batch creation for the
    // landed-code post-merge review. This is independent of `mark_merged`'s
    // own bookkeeping outcome and runs for a parked row too: the merge is a
    // terminal fact and no later path would trigger this review.
    maybe_trigger_post_merge_review(work_db, publisher, candidate, probe, host).await;
}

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
    disposition: crate::work::PrTerminalDisposition,
    reason: &str,
) {
    let mut execution_ids = match work_db.cancel_live_pr_review_guides_on_first_terminal_observation(
        chain_root_id,
        pr_url,
        disposition,
        reason,
    ) {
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
    match work_db.fail_pre_merge_review_batches_for_ended_pr_with_reason(chain_root_id, pr_url, Some(reason)) {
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
