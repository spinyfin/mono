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
