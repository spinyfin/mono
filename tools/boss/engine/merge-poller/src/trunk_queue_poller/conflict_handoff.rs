//! Handing a merge-side eviction to the conflict lane.
//!
//! Trunk evicts a PR before testing when it cannot build the merge commit.
//! That is a merge conflict, and the fix is the conflict lane's: rebase the
//! PR onto the latest target branch, then put it back in the queue.
//!
//! The eviction is acted on as it is observed. It cannot be left for the
//! regular conflict sweep, because that sweep starts from GitHub reporting
//! the PR `CONFLICTING`, and GitHub frequently does not: Trunk merges against
//! the queue's own base — the target branch plus whatever is queued ahead —
//! so a PR can be unmergeable there while GitHub still reads its head as
//! `MERGEABLE` with every required check green. Left to the sweep, such a PR
//! sits evicted with nothing fixing it.

use crate::host::{ConflictHandling, QueueConflictHandoff};
use crate::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT;
use crate::work::{ActiveTrunkMergeIntent, PendingMergeCheck, PrOpenState, StaticPrStateChecker};
use crate::{OpenPrMergeability, PrLifecycleState};

use super::{
    QueueAttention, TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND, TrunkEvictionEvidence, TrunkSweepContext,
    TrunkSweepOutcome, file_attention, snap_card_back_to_review,
};

/// Who is fixing the conflict behind an eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Remediation {
    /// A merge-conflict revision was created for this eviction.
    RevisionSpawned,
    /// A conflict remediation was already live on the PR.
    AlreadyInFlight,
    /// GitHub reports the PR conflicting too (or no conflict lane is wired),
    /// so the regular conflict sweep starts the fix when it next probes the
    /// PR.
    LeftToConflictSweep,
    /// Nothing automated will fix it; the reason is shown to the repo owner.
    NotStarted(String),
}

impl Remediation {
    /// The paragraph of the attention item that says what happens next.
    fn next_step(&self, target_branch: &str) -> String {
        match self {
            Self::RevisionSpawned => format!(
                "Boss created a merge-conflict revision that rebases the PR onto the latest \
                 `{target_branch}` and resolves the conflict. The PR is resubmitted to the queue \
                 automatically once that revision lands."
            ),
            Self::AlreadyInFlight => "A conflict resolution was already in progress for this PR, so nothing was \
                 added. The PR is resubmitted to the queue automatically once it lands."
                .to_owned(),
            Self::LeftToConflictSweep => "GitHub reports the PR as conflicting with its base, so the conflict \
                 resolver picks it up on its next sweep and spawns a conflict-resolution revision. The PR is \
                 resubmitted to the queue automatically once that lands."
                .to_owned(),
            Self::NotStarted(reason) => format!(
                "**Boss did not start an automatic rebase: {reason}.** Rebase the PR onto the latest \
                 `{target_branch}`, then click Merge again to requeue it."
            ),
        }
    }
}

/// Hand a merge-side eviction to the conflict lane.
///
/// The eviction is a *symptom*: Trunk could not construct the merge. No CI
/// attempt is consumed and no CI revision is spawned; the conflict lane is
/// asked for exactly one merge-conflict revision (see the module docs for why
/// this cannot wait for GitHub to report the conflict).
///
/// The intent is then marked [`TRUNK_INTENT_SUPERSEDED_BY_CONFLICT`].
/// `trunk_merge::needs_remediation` counts `last_trunk_state ∈ {failed,
/// pending_failure}` as "an eviction episode owns this slot", which makes
/// `mark_trunk_intent_superseded_by_conflict` a no-op after an eviction — and
/// then `conflict_watch::on_resolved`'s
/// `mark_trunk_intent_awaiting_resubmit(&[SUPERSEDED_BY_CONFLICT])` cannot fire
/// either, because the intent is still sitting at `failed`. Writing the
/// sentinel here is what keeps the PR's resubmit reachable: without it the
/// conflict would be resolved and the PR would never re-enter the queue.
///
/// Single-shot without needing the `ci_remediations` dedup table: the sentinel
/// is itself the dedup — `apply_resolved_state` returns early for a member
/// carrying it, and `probe_queue` diverts to `cancel_intent` before the
/// membership lookup. It is written only after the conflict lane has answered.
/// A pass that could not reach the lane because GitHub was unreadable forgets
/// the eviction instead, so the next pass sees it again; the lane itself never
/// adds a second revision while one is live.
pub(super) async fn hand_eviction_to_conflict_lane(
    ctx: &TrunkSweepContext<'_>,
    evidence_source: &dyn TrunkEvictionEvidence,
    conflict_lane: Option<&dyn ConflictHandling>,
    member: &ActiveTrunkMergeIntent,
    evidence: &str,
    colliding_pr: Option<u64>,
    outcome: &mut TrunkSweepOutcome,
) {
    let Some(remediation) = start_remediation(ctx, evidence_source, conflict_lane, member, colliding_pr).await else {
        // The PR is provably out of the queue, so the card leaves the Merging
        // lane now. The hand-off is still owed: the eviction is forgotten so
        // the next sweep resolves the entry again instead of reading it as
        // one already dealt with.
        snap_card_back_to_review(ctx, member, "trunk_queue_merge_failure", outcome).await;
        if let Err(err) = ctx.work_db.forget_trunk_merge_intent_eviction(&member.intent.id) {
            tracing::warn!(
                intent_id = %member.intent.id,
                work_item_id = %member.intent.work_item_id,
                ?err,
                "trunk queue poller: could not re-arm an eviction whose conflict remediation is still owed",
            );
        }
        return;
    };
    if let Err(err) = ctx
        .work_db
        .record_trunk_merge_intent_state(&member.intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
    {
        // Leaving the intent at `failed` would strand it, so this is worth a
        // warning — but not a fallback into the CI ledger, which is the very
        // misrouting being fixed. The next sweep re-observes the terminal
        // entry and retries this write.
        tracing::warn!(
            intent_id = %member.intent.id,
            work_item_id = %member.intent.work_item_id,
            ?err,
            "trunk queue poller: failed to hand a merge-side eviction to the conflict lane; retrying next cycle",
        );
        return;
    }
    outcome.merge_side_evictions += 1;
    tracing::info!(
        work_item_id = %member.intent.work_item_id,
        pr_url = %member.intent.pr_url,
        evidence,
        ?colliding_pr,
        ?remediation,
        "trunk queue poller: eviction was a merge failure, not a test failure; \
         handed to the conflict lane (no CI attempt consumed)",
    );
    let projected_resolving = matches!(
        remediation,
        Remediation::RevisionSpawned | Remediation::AlreadyInFlight | Remediation::LeftToConflictSweep
    ) && matches!(
        ctx.work_db
            .active_merge_intent(&member.intent.work_item_id, &member.intent.pr_url),
        Ok(Some(_))
    ) && matches!(
        ctx.work_db.start_merge_conflict_resolution(
            &member.intent.work_item_id,
            &member.intent.pr_url,
            if member.intent.target_branch.is_empty() {
                "main"
            } else {
                &member.intent.target_branch
            },
        ),
        Ok(true)
    );
    if projected_resolving {
        let _ = ctx.work_db.end_conflict_deferral(
            &member.intent.work_item_id,
            crate::work::ConflictDeferralEnd::MergeRequested,
        );
        ctx.publisher
            .publish_work_item_changed(
                &member.product_id,
                &member.intent.work_item_id,
                "merge_conflict_resolution_requested",
            )
            .await;
    } else {
        snap_card_back_to_review(ctx, member, "trunk_queue_merge_failure", outcome).await;
    }
    let title = match colliding_pr {
        Some(pr) => format!("Trunk could not merge this PR: it conflicted with queued PR #{pr}"),
        None => "Trunk could not merge this PR: it conflicts with the target branch".to_owned(),
    };
    file_attention(
        ctx,
        &member.product_id,
        &member.intent.work_item_id,
        QueueAttention {
            kind: TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND,
            title,
            body: format!(
                "{pr} was evicted from the Trunk merge queue **before any test ran** — {evidence}.\n\n\
                 This is a merge conflict, not a CI failure. The PR's own required checks are \
                 unaffected, so Boss did **not** flip the card to `ci_failure`, did **not** spawn a \
                 \"Fix failing CI\" revision, and consumed **no CI attempt budget**.\n\n\
                 {next_step}",
                pr = member.intent.pr_url,
                next_step = remediation.next_step(&member.intent.target_branch),
            ),
        },
        outcome,
    )
    .await;
}

/// Ask the conflict lane to fix the evicted PR. `None` means the PR could not
/// be read from GitHub or the lane hit a retryable failure, so nothing was
/// decided and the caller must retry on the next sweep.
async fn start_remediation(
    ctx: &TrunkSweepContext<'_>,
    evidence_source: &dyn TrunkEvictionEvidence,
    conflict_lane: Option<&dyn ConflictHandling>,
    member: &ActiveTrunkMergeIntent,
    colliding_pr: Option<u64>,
) -> Option<Remediation> {
    let Some(lane) = conflict_lane else {
        return Some(Remediation::LeftToConflictSweep);
    };
    let Some(snapshot) = evidence_source.pr_snapshot(&member.intent.pr_url).await else {
        tracing::warn!(
            work_item_id = %member.intent.work_item_id,
            pr_url = %member.intent.pr_url,
            "trunk queue poller: could not read an evicted PR to start its conflict remediation; \
             retrying next cycle",
        );
        return None;
    };
    match &snapshot.state {
        // GitHub agrees the head conflicts: the regular sweep owns that case,
        // mechanical rebase included, and reaches it on its next probe.
        PrLifecycleState::Open(status) if status.mergeability == OpenPrMergeability::Conflict => {
            Some(Remediation::LeftToConflictSweep)
        }
        // The case the sweep never sees: mergeable (or not yet computed) on
        // GitHub, unmergeable in the queue.
        PrLifecycleState::Open(_) => {
            let candidate = PendingMergeCheck {
                work_item_id: member.intent.work_item_id.clone(),
                product_id: member.product_id.clone(),
                pr_url: member.intent.pr_url.clone(),
            };
            let handoff = lane
                .on_queue_conflict_eviction(
                    ctx.work_db,
                    ctx.publisher,
                    &StaticPrStateChecker(PrOpenState::Open),
                    &candidate,
                    &snapshot,
                    colliding_pr,
                )
                .await;
            match handoff {
                QueueConflictHandoff::RevisionSpawned => Some(Remediation::RevisionSpawned),
                QueueConflictHandoff::AlreadyInFlight => Some(Remediation::AlreadyInFlight),
                QueueConflictHandoff::NotStarted { reason } => Some(Remediation::NotStarted(reason)),
                QueueConflictHandoff::RetryableFailure { reason } => {
                    tracing::warn!(
                        work_item_id = %member.intent.work_item_id,
                        pr_url = %member.intent.pr_url,
                        reason,
                        "trunk queue poller: conflict lane hit a retryable failure for an evicted PR; \
                         retrying next cycle",
                    );
                    None
                }
            }
        }
        PrLifecycleState::Merged | PrLifecycleState::ClosedUnmerged => {
            Some(Remediation::NotStarted("the PR is no longer open".to_owned()))
        }
    }
}
