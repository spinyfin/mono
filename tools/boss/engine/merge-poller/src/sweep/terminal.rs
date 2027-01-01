//! Terminal PR close/orphan-settlement helpers split out of [`super`].

use super::*;

/// On-close counterpart to [`super::mark_merged`]: retire a chore whose bound PR
/// was closed **without** merging. Parallel structure, deliberately much
/// thinner — a closed-unmerged PR has no base ref to auto-populate a doc
/// pointer from and no dependent Populator enqueue, since nothing shipped.
///
/// `chore-lifecycle-pr-closed-unmerged.md` — PR closure is a definitive
/// human signal that this attempt is over; the engine must NOT spawn a redo
/// execution here (that would contradict the human's decision to close
/// without merging). If the work should be redone, a human moves the row
/// back to `todo`/`active` manually.
pub(crate) async fn mark_closed_unmerged(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
) -> bool {
    if let Err(err) = work_db.clear_main_red_waits_for_parent(&candidate.work_item_id, false) {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            ?err,
            "merge poller: failed to clear main-red waits on closed-unmerged PR",
        );
    }
    let updated = match work_db.mark_chore_pr_closed_unmerged(&candidate.work_item_id, &candidate.pr_url) {
        Ok(Some(task)) => task,
        Ok(None) => return false,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "merge poller: failed to mark work item closed-unmerged",
            );
            return false;
        }
    };
    publisher
        .publish_work_item_changed(&candidate.product_id, &updated.id, "pr_closed_unmerged")
        .await;
    publisher.kick_scheduler();
    tracing::info!(
        work_item_id = %updated.id,
        kind = %updated.kind,
        pr_url = %candidate.pr_url,
        "merge poller: PR closed without merge; work item retired to done \
         (closed-unmerged — not a merge)",
    );
    true
}

/// Settle the `in_review` revisions of a chain whose root is terminal or
/// deleted, once a probe reports their PR merged or closed. A no-op while the
/// PR is open.
///
/// The root's own merged or closed transition is what settles a chain's
/// revisions; this is that step for a chain whose root will never make it.
/// A merge into a branch other than the default did not land the work, so it
/// is recorded as a close: the root that would have carried a base refusal
/// is not there to carry it.
pub(crate) async fn settle_orphaned_revision_chain(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    completion_handler: Option<&dyn CompletionRequests>,
    chain: &crate::work::OrphanedRevisionChain,
    probe: &PrLifecycleProbe,
    outcome: &mut SweepOutcome,
) {
    let (close, reason, guide_reason, disposition) = match &probe.state {
        PrLifecycleState::Open(_) => return,
        PrLifecycleState::Merged if probe.base_branch_error.is_none() => (
            crate::work::PrClose::Merged,
            "pr_merged",
            "parent PR merged",
            crate::work::PrTerminalDisposition::Merged,
        ),
        PrLifecycleState::Merged => (
            crate::work::PrClose::ClosedUnmerged,
            "pr_closed_unmerged",
            "PR closed unmerged",
            crate::work::PrTerminalDisposition::MergedUnlanded,
        ),
        PrLifecycleState::ClosedUnmerged => (
            crate::work::PrClose::ClosedUnmerged,
            "pr_closed_unmerged",
            "PR closed unmerged",
            crate::work::PrTerminalDisposition::ClosedUnmerged,
        ),
    };
    // Keyed on the probe, not `close`: a PR merged into the wrong base was not
    // closed, so its setup is still wanted.
    let setup_close = match probe.state {
        PrLifecycleState::ClosedUnmerged => crate::work::PrClose::ClosedUnmerged,
        _ => crate::work::PrClose::Merged,
    };
    if let Err(err) = work_db.end_orphaned_required_human_setup_pr(chain, setup_close) {
        tracing::warn!(
            chain_root_id = %chain.chain_root_id,
            pr_url = %chain.pr_url,
            ?err,
            "merge poller: failed to record the end of a PR with required setup",
        );
    }
    let settled = match work_db.settle_orphaned_revisions_after_pr_close(&chain.chain_root_id, &chain.pr_url, close) {
        Ok(settled) => settled,
        Err(err) => {
            tracing::warn!(
                chain_root_id = %chain.chain_root_id,
                pr_url = %chain.pr_url,
                ?err,
                "merge poller: failed to settle revisions left in review by a closed PR",
            );
            return;
        }
    };
    stop_live_review_guides(
        work_db,
        completion_handler,
        &chain.chain_root_id,
        &chain.pr_url,
        disposition,
        guide_reason,
    )
    .await;
    if settled.is_empty() {
        return;
    }
    tracing::info!(
        chain_root_id = %chain.chain_root_id,
        pr_url = %chain.pr_url,
        basis = close.orphaned_revision_basis(),
        revisions = ?settled,
        "merge poller: PR ended with its owning row already terminal or deleted; revisions in review moved to done",
    );
    for revision_id in &settled {
        publisher
            .publish_work_item_changed(&chain.product_id, revision_id, reason)
            .await;
    }
    publisher.kick_scheduler();
    outcome.orphaned_revisions_settled += settled.len();
}

pub(crate) async fn mark_merged(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    host: Option<&dyn SweepHost>,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> bool {
    // Every merge-completion caller shares this guard: a merge into a branch
    // other than the default does not land the work.
    if probe.base_branch_error.is_some() {
        if let Some(open) = super::open_base_refusals(work_db, candidate) {
            super::refuse_unlanded_base(work_db, publisher, candidate, probe, &open).await;
        }
        return false;
    }
    let observation = match work_db.observe_chore_pr_merged_with_plan_gate_at_head(
        &candidate.work_item_id,
        &candidate.pr_url,
        probe.head_ref_oid.as_deref(),
        publisher.feature_flag_enabled("background_coordinator"),
    ) {
        Ok(observation) => observation,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "merge poller: failed to mark work item merged",
            );
            return false;
        }
    };
    if let Some(prior) = observation.cleared_queue_state.as_deref() {
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            prior_merge_queue_state = prior,
            new_merge_queue_state = Option::<&str>::None,
            in_merge_queue = probe.in_merge_queue,
            auto_merge_enabled = probe.auto_merge_enabled,
            "merge poller: card Merging lane state changed",
        );
    }
    if let Some(head) = probe.head_ref_oid.as_deref() {
        let requeue = work_db
            .merge_queue_requeue_for_head(&candidate.work_item_id, head)
            .ok()
            .flatten();
        match work_db.mark_merge_queue_requeue_merged(&candidate.work_item_id, head) {
            Ok(true) => {
                if let Some(row) = requeue {
                    // Fail-then-pass is the flaky-test evidence: keep the
                    // failed checks, queue construction and head available
                    // even though no production reader consumes the row yet.
                    tracing::info!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        pr_head_sha = head,
                        queue_commit_sha = ?row.queue_commit_sha,
                        queue_base_sha = ?row.queue_base_sha,
                        failed_checks = %row.failed_checks,
                        requeue_status = %row.status,
                        merged_result = if row.status == "failed_again" { "merged_after_repair" } else { "merged" },
                        "merge poller: merge-queue requeue failed then passed",
                    );
                }
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "merge poller: failed to record the merged result of a merge-queue requeue",
                );
            }
        }
    }
    let Some(updated) = observation.completed_task else {
        if observation.changed {
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "pr_merge_observed")
                .await;
        }
        return false;
    };
    publisher
        .publish_work_item_changed(&candidate.product_id, &updated.id, "pr_merged")
        .await;
    // Kick the scheduler so any auto-unblocked dependents (whose
    // executions were just promoted to `ready` by the dep cascade)
    // are dispatched promptly rather than waiting for the next
    // external event or reconciler tick.
    publisher.kick_scheduler();
    tracing::info!(
        work_item_id = %updated.id,
        kind = %updated.kind,
        pr_url = %candidate.pr_url,
        "merge poller: PR merged; work item moved to done",
    );
    // Auto-populate the per-task doc pointer on merge for every kind.
    // The project-level design-doc pointer is a separate mechanism
    // (the `kind=design` + project_id arm below). Errors are logged
    // inside the detector.
    let Some(host) = host else {
        return true;
    };
    host.on_task_doc_pr_merged(
        work_db,
        &updated.id,
        &candidate.product_id,
        &candidate.pr_url,
        probe.base_ref_name.as_deref(),
    )
    .await;
    if matches!(updated.kind, TaskKind::Design | TaskKind::DesignPostmortem)
        && let Some(ref project_id) = updated.project_id
    {
        host.on_design_pr_merged(
            work_db,
            &updated.id,
            &candidate.product_id,
            project_id,
            &candidate.pr_url,
            probe.base_ref_name.as_deref(),
        )
        .await;

        // Materialise the worker-submitted plan after recording the merged
        // design-doc pointer. The background pass validates the stored plan
        // and stages tasks; missing or invalid plans create no implementation
        // work. No model or document-fetch call is made here.
        //
        // Only the initial `design` task triggers this: a postmortem's PR
        // updates the *existing* doc to reflect what already shipped, not a
        // fresh "Proposed implementation task breakdown" the Populator
        // should materialise into new work — re-running it here would spawn
        // a duplicate task batch off a doc that was never meant to seed one.
        if updated.kind == TaskKind::Design {
            host.enqueue_from_merge(
                work_db,
                PopulationRequest {
                    project_id: project_id.clone(),
                    product_id: candidate.product_id.clone(),
                    design_task_id: updated.id.clone(),
                    pr_url: candidate.pr_url.clone(),
                },
            );
        }
    }
    true
}
