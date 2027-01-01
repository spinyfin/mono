//! What a standing merge request means once its item can be merged again.
//!
//! A merge request outlives the attempt it started (see
//! `boss_work_db::merge_intent` for what records and ends one, and
//! `tools/boss/docs/merge-intent.md` for the lifecycle). When that attempt
//! has ended, whatever ended it has been fixed, and the card is back in
//! Review's Ready section, [`settle_after_clean_probe`] decides what the
//! request is now worth.
//!
//! The request sticks through verified conflict and CI repairs. Changed heads
//! must pass semantic comparison against the originally approved patch before
//! resubmission: a new SHA is not itself a review. Ready-section gates still
//! block unaddressed review findings.
//! Repeated submissions without a new repair are bounded by
//! [`MAX_AUTOMATIC_MERGES`]; new equivalent repairs get a fresh allowance.

use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::{
    MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED, MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_ATTEMPT_ENDED,
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
    MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED, MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
    MERGE_INTENT_REASON_REMERGE_LIMIT, MERGE_INTENT_REASON_REMERGE_REFUSED, MERGE_INTENT_REASON_REMERGE_UNANSWERED,
    MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX, MergeIntent, ReviewSection, Task, WorkItem,
};

use crate::merge_conflict_handoff::{ConflictReport, ConflictReportOutcome, ConflictSource, report_conflict};
use crate::merge_mechanism::MergeMechanism;
use crate::merge_when_ready::{
    DirectMergeExecutor, DirectMergeSuccess, MergeNotAnswered, MergeabilityUnsettled, WaitingForChecks,
    is_merge_conflict, merge_transient_retry_enabled, schedule_merge_retry,
};
use crate::work::{
    MergeIntentDeltaFindingsWait, MergeIntentDeltaReviewStatus, MergeIntentEnd, MergeIntentRearm,
    MergeIntentRemediation, PendingMergeCheck, WorkDb,
};

/// Maximum failed delta review batches before reporting an operational failure.
const MAX_DELTA_REVIEW_DISPATCH_ATTEMPTS: i64 = 3;

/// Runtime options controlling kill-switched merge-intent continuation paths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettleOptions {
    /// Automatically re-review a head published by engine repairs.
    pub auto_review_bounce: bool,
    /// End scope/decision escalations on the Ready card instead of asking.
    pub repair_return_to_ready: bool,
    /// Whether `merge_intent_keep_minor_review_fix` is enabled.
    pub keep_minor_review_fix: bool,
    /// Whether `merge_intent_delta_ai_review` is enabled.
    pub delta_ai_review: bool,
    /// Whether `merge_flow_review_wakeup` is enabled. When on, bounce
    /// settlement continues in the same pass after attaching an already-
    /// completed full-pair review, and recorded delta batches use retry backoff.
    /// When off, bounce only records progress and failed batches retry immediately.
    pub review_wakeup: bool,
}

/// Runtime options pairing [`SettleOptions`] with the
/// `merge_intent_remediation_diff_review` kill-switch state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemediationSettleOptions {
    pub settle: SettleOptions,
    /// Whether `merge_intent_remediation_diff_review` is enabled.
    pub remediation_diff_review: bool,
}

/// Dispatches a pre-merge AI review batch with the normal reviewer pair on a
/// repaired PR head whose diff check flagged changes.
#[async_trait::async_trait]
pub trait DeltaReviewDispatcher: Send + Sync {
    async fn dispatch_delta_review(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        pr_url: &str,
        expected_head: &str,
    ) -> anyhow::Result<boss_work_db::ReviewBatchDispatch>;
}

/// Production delta review dispatcher: fetches live PR metadata, verifies the
/// PR is open at `expected_head`, and enqueues the normal reviewer pair
/// (`single_reviewer_light = false`) via `request_delta_review_batch_for_pool`.
pub struct LiveDeltaReviewDispatcher {
    review_pool_size: usize,
}

impl LiveDeltaReviewDispatcher {
    pub fn new(review_pool_size: usize) -> Self {
        Self { review_pool_size }
    }
}

#[async_trait::async_trait]
impl DeltaReviewDispatcher for LiveDeltaReviewDispatcher {
    async fn dispatch_delta_review(
        &self,
        db: &WorkDb,
        work_item_id: &str,
        pr_url: &str,
        expected_head: &str,
    ) -> anyhow::Result<boss_work_db::ReviewBatchDispatch> {
        db.refuse_if_parked(work_item_id)?;
        let metadata = boss_engine_completion::review_admission::fetch_review_admission_metadata(pr_url.to_owned())
            .await
            .map_err(|err| anyhow::anyhow!("cannot start delta review batch: PR metadata unavailable: {err}"))?;
        match metadata.get("state").and_then(serde_json::Value::as_str) {
            Some("OPEN") => {}
            Some(state) => anyhow::bail!("cannot start delta review batch: PR is {state}"),
            None => anyhow::bail!("cannot start delta review batch: PR metadata omitted open state"),
        }
        let live_head = metadata
            .get("headRefOid")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if live_head != expected_head {
            anyhow::bail!("cannot start delta review batch: PR head moved from {expected_head} to {live_head}");
        }
        let mut input = boss_engine_completion::review_batch_input_from_metadata(db, work_item_id, pr_url, metadata)?;
        // Always use the normal reviewer pair for merge-intent delta reviews.
        input.single_reviewer_light = false;
        db.request_delta_review_batch_for_pool(input, self.review_pool_size)
    }
}

/// How many times the engine resubmits the same head before asking for review.
/// A newly verified, semantically equivalent repair resets this count.
/// Each automatic fix is already bounded by its own budget; this bounds a
/// merge that keeps being accepted and keeps not completing.
pub(crate) const MAX_AUTOMATIC_MERGES: i64 = 3;

/// How many settles in a row may find GitHub unreachable before the request
/// ends, when `merge_transient_retry` is off. A momentary outage must not
/// cancel a person's Merge click; an outage that outlasts this many settles
/// is reported as what it is. When the flag is on, durable bounded retries
/// replace this in-memory allowance.
pub(crate) const MAX_UNANSWERED_REMERGES: u32 = 5;

/// One request's run of unanswered re-requests, with what it takes to tell
/// whether the request still stands.
struct UnansweredRemerges {
    work_item_id: String,
    pr_url: String,
    tries: u32,
}

/// Consecutive re-requests that got no answer from GitHub, per request id.
/// Kept in memory: a restart gives a request a fresh allowance, which only
/// delays the sentence a long outage ends with. Entries for requests that
/// ended some other way (a new head, withdrawn, merged) are dropped the next
/// time any request records a try, so the map only ever holds live requests.
static UNANSWERED_REMERGES: LazyLock<Mutex<HashMap<String, UnansweredRemerges>>> = LazyLock::new(Default::default);

fn note_unanswered_remerge(db: &WorkDb, intent: &MergeIntent) -> u32 {
    let mut counts = UNANSWERED_REMERGES.lock().unwrap_or_else(|e| e.into_inner());
    counts.retain(|id, run| {
        id == &intent.id
            || matches!(
                db.active_merge_intent(&run.work_item_id, &run.pr_url),
                Ok(Some(active)) if active.id == *id
            )
    });
    let run = counts.entry(intent.id.clone()).or_insert_with(|| UnansweredRemerges {
        work_item_id: intent.work_item_id.clone(),
        pr_url: intent.pr_url.clone(),
        tries: 0,
    });
    run.tries += 1;
    run.tries
}

fn forget_unanswered_remerges(intent_id: &str) {
    UNANSWERED_REMERGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(intent_id);
}

/// Why a merge may be requested again without asking the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemergeBasis {
    /// The PR head is the one the person approved.
    Unchanged,
    /// A verified repair must pass the semantic comparison before submission.
    Repair,
    /// An automatic PR review-finding revision must pass the stricter
    /// minor-change significance review against the originally approved head.
    ReviewFix,
}

impl RemergeBasis {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "pr_unchanged",
            Self::Repair => "repair",
            Self::ReviewFix => "review_fix",
        }
    }
}

/// Claimed parked-request intent IDs whose settlement task is currently
/// executing in this process. While an ID is in this set, background
/// reconciliation skips it so it never races the live task. Dropping the
/// [`ParkedRequestClaimGuard`] (on completion, cancellation, or panic) or
/// restarting the engine clears the entry so reconciliation recovers it.
static IN_FLIGHT_PARKED_CLAIMS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// RAII guard keeping `intent_id` registered in [`IN_FLIGHT_PARKED_CLAIMS`]
/// for the lifetime of an in-process parked-request settlement task.
pub struct ParkedRequestClaimGuard {
    intent_id: String,
}

impl Drop for ParkedRequestClaimGuard {
    fn drop(&mut self) {
        IN_FLIGHT_PARKED_CLAIMS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.intent_id);
    }
}

/// Register `intent_id` as actively being settled by an in-process task.
#[cfg(test)]
pub(crate) fn track_parked_request_claim(intent_id: impl Into<String>) -> ParkedRequestClaimGuard {
    let intent_id = intent_id.into();
    IN_FLIGHT_PARKED_CLAIMS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(intent_id.clone());
    ParkedRequestClaimGuard { intent_id }
}

/// Publish a durable claim while excluding background recovery until its live owner is registered.
pub fn record_parked_request_claim(
    db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
) -> anyhow::Result<(String, ParkedRequestClaimGuard)> {
    record_parked_request_claim_with(db, work_item_id, pr_url, || {})
}

fn record_parked_request_claim_with(
    db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    after_commit: impl FnOnce(),
) -> anyhow::Result<(String, ParkedRequestClaimGuard)> {
    let mut claims = IN_FLIGHT_PARKED_CLAIMS.lock().unwrap_or_else(|e| e.into_inner());
    let intent = db.record_claimed_merge_intent(work_item_id, pr_url)?;
    after_commit();
    claims.insert(intent.id.clone());
    Ok((intent.id.clone(), ParkedRequestClaimGuard { intent_id: intent.id }))
}

/// What to do with a standing request whose item is mergeable again.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// A fix the engine owes has not started yet, or the current PR head has
    /// not been observed yet. Look again next probe.
    Wait,
    /// The request still stands: request the merge again, pinned to `head`.
    Remerge { head: String, basis: RemergeBasis },
    /// The engine needs the repo owner's confirmation to merge `head` (or leave
    /// the PR in review): keep the standing request held and raise a decision.
    AskOwner {
        head: Option<String>,
        cause: crate::work::merge_intent_decision::MergeDecisionCause,
        detail: String,
    },
    /// The request ends and the card stays in Review with this explanation.
    Return(MergeIntentEnd),
}

/// What the engine holds about the item when it decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
struct Facts {
    /// The fixes it started since the merge was requested.
    remediation: MergeIntentRemediation,
    /// A finished repair (or automatic review-finding revision when enabled)
    /// records the current head. A started or failed attempt alone cannot
    /// account for it. Semantic review compares the whole repaired patch with
    /// the original approval before submission.
    head_accounted_for: bool,
    /// `current_head` was durably re-approved by an automatic delta review or
    /// trivial review-fix skip (`delta_review_approved`).
    head_reapproved: bool,
    /// The product merges through GitHub directly, so the engine can request
    /// the merge again. A Trunk product is resubmitted by its own standing
    /// submission; once that has ended there is nothing here to resubmit it.
    can_remerge: bool,
    /// The product's Trunk submission was cancelled for a review fix and is
    /// kept until the hold is released, so there is something to resubmit.
    held_submission: bool,
    /// Whether the kill switch `merge_intent_keep_minor_review_fix` is enabled.
    /// Default false falls back to ending the request on any review-finding revision.
    keep_minor_review_fix: bool,
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// How long the engine waits for a CI-fix attempt to be minted after a
/// failed-checks dequeue before treating the obligation as abandoned.
/// Rebounce is expected on the same sweep as the dequeue; ten minutes
/// covers a deferred mint while a rebase or conflict resolution finishes.
pub(crate) const FIX_OWED_GIVE_UP_AFTER_SECS: i64 = 10 * 60;

/// Decide from the approved head, the last probed head and verified repairs.
/// Changed repaired heads then pass semantic review before submission.
fn decide(intent: &MergeIntent, current_head: Option<&str>, facts: Facts) -> Outcome {
    if let Some(current) = current_head
        && intent.reason.as_deref() == Some(crate::work::merge_intent_decision::OWNER_APPROVED_REMERGE_REASON)
        && intent.decided_head_sha.as_deref() == Some(current)
        && (facts.can_remerge || facts.held_submission)
    {
        if intent.automatic_merges >= MAX_AUTOMATIC_MERGES {
            return Outcome::Return(MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_REMERGE_LIMIT,
                detail: Some(format!(
                    "Review before merging again: the merge was requested again automatically {MAX_AUTOMATIC_MERGES} times on the same head and has not completed."
                )),
                decided_head_sha: Some(current.to_owned()),
            });
        }
        return Outcome::Remerge {
            head: current.to_owned(),
            basis: RemergeBasis::Repair,
        };
    }

    let remediation = facts.remediation;
    if remediation.fix_owed {
        // Age of the unfulfilled obligation alone: an earlier, unrelated CI
        // attempt does not satisfy it, and one for this obligation would have
        // cleared `fix_owed`.
        let stale = remediation
            .fix_owed_age_secs
            .is_some_and(|age| age >= FIX_OWED_GIVE_UP_AFTER_SECS);
        if stale {
            return Outcome::AskOwner {
                head: current_head.map(str::to_owned),
                cause: crate::work::merge_intent_decision::MergeDecisionCause::QueueCiFixNotStarted,
                detail:
                    "Review before merging again: the merge left the queue on failed checks and no CI fix was started."
                        .to_owned(),
            };
        }
        return Outcome::Wait;
    }
    let Some(current) = current_head else {
        // Current PR head has not been observed in the status snapshot yet;
        // keep the standing request and wait for the next probe.
        return Outcome::Wait;
    };
    let Some(approved) = intent.approved_head_sha.as_deref() else {
        // Without a recorded baseline head the engine cannot confirm nothing
        // changed on its own; ask the owner rather than silently dropping it.
        return Outcome::AskOwner {
            head: Some(current.to_owned()),
            cause: crate::work::merge_intent_decision::MergeDecisionCause::ApprovedHeadUnrecorded,
            detail: "Review before merging again: the merge ended and the PR could not be confirmed unchanged."
                .to_owned(),
        };
    };
    let has_review_fix = remediation.review_fix_revisions > 0
        || intent.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX);
    if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX) && !facts.keep_minor_review_fix {
        return Outcome::Return(MergeIntentEnd {
            status: MERGE_INTENT_INVALIDATED,
            reason: MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
            detail: Some(
                "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again."
                    .to_owned(),
            ),
            decided_head_sha: current_head.map(str::to_owned),
        });
    }
    let unchanged = approved == current;
    // A submission taken out of the queue for a review fix goes back in even
    // when the fix left the approved head as it was.
    if facts.held_submission && unchanged {
        return Outcome::Remerge {
            head: current.to_owned(),
            basis: RemergeBasis::Unchanged,
        };
    }
    let started = remediation.ci_fixes > 0
        || remediation.conflict_resolutions > 0
        || remediation.base_updates > 0
        || has_review_fix
        || (unchanged && facts.head_reapproved);
    let fixes = started && facts.head_accounted_for;
    // The request sticks when the PR is what was approved, or when only the
    // engine's own fixes changed it and semantic review can judge the
    // result. A head that moved with no fix to account for it never does.
    // A new head from an accounted repair is compared even when this product
    // does not merge through GitHub: a SHA change is not itself a review.
    // Whenever a review-finding revision ran since approval, require the
    // stricter ReviewFix significance gate even if a CI or conflict repair
    // also ran afterward. A hold still waiting on the delta reviewer pair
    // is the exception: a later accounted repair must take the Repair path
    // so only a clean pair verdict can release it.
    let basis = if unchanged && (fixes || has_review_fix) {
        Some(RemergeBasis::Unchanged)
    } else if fixes && has_review_fix && intent.reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW) {
        Some(RemergeBasis::ReviewFix)
    } else if fixes {
        Some(RemergeBasis::Repair)
    } else {
        None
    };
    if let Some(basis) =
        basis.filter(|b| facts.can_remerge || matches!(*b, RemergeBasis::Repair | RemergeBasis::ReviewFix))
    {
        if facts.can_remerge
            && intent.automatic_merges >= MAX_AUTOMATIC_MERGES
            && intent.decided_head_sha.as_deref().unwrap_or(approved) == current
        {
            return Outcome::Return(MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_REMERGE_LIMIT,
                detail: Some(format!(
                    "Review before merging again: the merge was requested again automatically {MAX_AUTOMATIC_MERGES} times on the same head and has not completed."
                )),
                decided_head_sha: Some(current.to_owned()),
            });
        }
        return Outcome::Remerge {
            head: current.to_owned(),
            basis,
        };
    }
    if unchanged {
        return Outcome::Return(MergeIntentEnd {
            status: MERGE_INTENT_LAPSED,
            reason: MERGE_INTENT_REASON_ATTEMPT_ENDED,
            detail: Some(format!(
                "Merge again to retry: the merge at {} did not complete and the PR is unchanged.",
                short(approved)
            )),
            decided_head_sha: Some(current.to_owned()),
        });
    }
    let heads = format!("({} → {})", short(approved), short(current));
    // What to do and why come first: a card shows about two lines of this.
    let detail = if started {
        format!("Review before merging again: the PR changed beyond what the automatic fixes account for {heads}.")
    } else {
        format!("Review before merging again: the PR changed without an automatic fix {heads}.")
    };
    Outcome::Return(MergeIntentEnd {
        status: MERGE_INTENT_NEEDS_REVIEW,
        reason: MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
        detail: Some(detail),
        decided_head_sha: Some(current.to_owned()),
    })
}

/// Repairs ran and none accounts for `head`: say which record is missing in
/// the sentence stored with the ended request, so the owner (and whoever
/// reads the row later) can tell an outside edit from a repair whose record
/// is incomplete. The request ends either way; failing to read the record
/// only leaves the sentence as it was.
fn name_missing_repair_evidence(db: &WorkDb, intent: &MergeIntent, head: &str, end: &mut MergeIntentEnd) {
    match db.merge_intent_repair_evidence_gap(intent, head) {
        Ok(Some(gap)) => {
            tracing::warn!(
                work_item_id = %intent.work_item_id,
                pr_url = %intent.pr_url,
                approved_head = intent.approved_head_sha.as_deref().unwrap_or_default(),
                head,
                missing = gap.code(),
                "merge intent: no automatic fix accounts for the PR head",
            );
            if let Some(detail) = end.detail.as_mut() {
                detail.push(' ');
                detail.push_str(&gap.sentence(head));
            }
        }
        Ok(None) => {}
        Err(err) => tracing::warn!(
            work_item_id = %intent.work_item_id,
            pr_url = %intent.pr_url,
            ?err,
            "merge intent: could not read which repair record is missing",
        ),
    }
}

/// What settling a request did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Settled {
    /// A parked Trunk submission was recovered for resubmission.
    RecoveredParkedResubmit,
    /// The request ended and the card stays in Review.
    Ended(MergeIntentEnd),
    /// Review progress or a review ending changed the card explanation.
    ReviewProgress,
    /// A temporary GitHub failure scheduled a bounded retry and updated the card detail.
    RetryScheduled,
    /// GitHub refused the merge for a conflict. The request stands and the
    /// engine owes it a fix.
    ConflictHandedOff,
    /// The merge was requested again and the request still stands.
    Remerged {
        head: String,
        basis: RemergeBasis,
        automatic_merges: i64,
    },
}

/// Settle the standing merge request for `candidate`, if it has one and its
/// card is back in Review's Ready section with a mergeable PR, no merge
/// attempt and no fix in flight. Called on a definitive clean probe of an
/// item that is not parked. Ready is the engine's grouping of reviewable
/// cards (`classify_review_section`): in review, not blocked, no revision
/// queued or running, no AI review pending, with unaddressed findings, or
/// still due for the current head, required CI green. Ready can also hold
/// a deferred-conflict card that is otherwise reviewable; settling still
/// requires `pr_mergeable_state == mergeable`, so those cards wait.
/// A queue-rejection badge can outlive its cause. Settle once the card
/// would otherwise be Ready, preserving every CI, revision and AI-review gate.
fn review_section_allows_settle(task: &Task, strip_any_queue_marker: bool, waiting_in_ready: bool) -> bool {
    if task.ci_required_state.as_deref() != Some("success") {
        return false;
    }
    if waiting_in_ready
        && matches!(
            task.ai_review_state.as_deref(),
            Some(crate::work::AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS | crate::work::AI_REVIEW_STATE_NOT_REVIEWED)
        )
    {
        return false;
    }
    if task.merge_queue_state.as_deref() == Some("resolving_conflicts")
        || (strip_any_queue_marker && task.merge_queue_state.is_some())
    {
        // The standing request keeps the card in Merging while fixes run (and
        // a stale lane marker on `tasks` before the live-submission check below
        // would otherwise suppress `review_section` to `None`).
        // Apply the ordinary Ready gates without that presentation marker.
        let mut review = task.clone();
        review.merge_queue_state = None;
        return crate::work::would_be_ready_without_queue_rejection(&review, waiting_in_ready);
    }
    match task.review_section {
        Some(ReviewSection::Ready) => true,
        Some(ReviewSection::Blocked)
            if task
                .merge_blocking_state
                .as_ref()
                .is_some_and(|state| state.blocks_review_progress())
                && crate::work::would_be_ready_without_queue_rejection(task, waiting_in_ready) =>
        {
            true
        }
        _ => false,
    }
}

/// `executor` requests the merge again when the request still stands. It is
/// the executor the Merge button uses, so a re-request is the same GitHub
/// call a person's click makes, pinned to the head that was checked here.
pub async fn settle_after_clean_probe(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
) {
    settle_after_clean_probe_with_options(
        db,
        publisher,
        candidate,
        executor,
        review,
        None,
        SettleOptions::default(),
    )
    .await;
}

/// Like [`settle_after_clean_probe`], passing live kill-switch options and the
/// delta AI review dispatcher so flagged automatic repairs can dispatch the
/// normal AI reviewer pair on the delta instead of asking the owner.
pub async fn settle_after_clean_probe_with_options(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    options: SettleOptions,
) {
    settle_after_clean_probe_with_remediation_review(
        db,
        publisher,
        candidate,
        executor,
        review,
        delta_review,
        RemediationSettleOptions {
            settle: options,
            remediation_diff_review: true,
        },
    )
    .await;
}

/// Like [`settle_after_clean_probe_with_options`], also carrying the live
/// `merge_intent_remediation_diff_review` kill-switch state.
pub async fn settle_after_clean_probe_with_remediation_review(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    options: RemediationSettleOptions,
) {
    if matches!(
        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url),
        Ok(Some(_))
    ) && let Ok(Some(snapshot)) = db.get_pr_status_snapshot(&candidate.work_item_id)
        && let Some(head) = snapshot.head_sha.as_deref()
    {
        match db.retire_settled_remediation_attempts_for_clean_head(&candidate.work_item_id, &candidate.pr_url, head) {
            Ok(results) => {
                for result in results {
                    crate::ci_watch::apply_retired_signal(db, publisher, None, candidate, result).await;
                }
            }
            Err(err) => tracing::warn!(?err, "merge intent: could not retire clean-head signals"),
        }
    }
    match settle_with_remediation_options(
        db,
        candidate,
        executor,
        review,
        delta_review,
        options,
        publisher.feature_flag_enabled("background_coordinator"),
    )
    .await
    {
        Ok(Some(Settled::Ended(end))) => {
            // Logged where every ending is, at once, so one made here and one
            // a trigger made read the same in the engine log.
            if let Err(err) = db.trace_ended_merge_intents() {
                tracing::warn!(?err, "merge intent: could not trace ended merge requests");
            }
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                status = end.status,
                reason = end.reason,
                decided_head_sha = ?end.decided_head_sha,
                "merge intent: item is mergeable again; request ended and card left in review",
            );
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "merge_intent_settled")
                .await;
        }
        Ok(Some(Settled::Remerged {
            head,
            basis,
            automatic_merges,
        })) => {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                head_sha = %head,
                reason = basis.as_str(),
                automatic_merges,
                "merge intent: item is mergeable again; request kept and merge requested again",
            );
            publisher
                .publish_work_item_runtime_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "merge_intent_remerged",
                )
                .await;
        }
        Ok(Some(Settled::ReviewProgress)) => {
            db.trace_ended_merge_intents().ok();
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "merge_repair_review")
                .await;
        }
        Ok(Some(Settled::RetryScheduled)) => {
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "merge_retry_scheduled")
                .await;
        }
        Ok(Some(Settled::ConflictHandedOff)) => {
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "merge_conflict_resolution_requested",
                )
                .await;
        }
        Ok(None) => {}
        Ok(Some(Settled::RecoveredParkedResubmit)) => {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "merge intent: recovered claimed parked Trunk request on clean probe; marked awaiting resubmit",
            );
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "trunk_merge_resubmit_requested",
                )
                .await;
        }
        Err(err) => {
            tracing::warn!(?err, work_item_id = %candidate.work_item_id, "merge intent: could not settle the standing merge request")
        }
    }
    maybe_schedule_review_fix_retry_wake(db, candidate);
}

static SCHEDULED_REVIEW_FIX_RETRIES: LazyLock<Mutex<HashSet<(std::path::PathBuf, String, String)>>> =
    LazyLock::new(Default::default);

fn maybe_schedule_review_fix_retry_wake(db: &WorkDb, candidate: &PendingMergeCheck) {
    let Ok(Some(intent)) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url) else {
        return;
    };
    if intent.reason.as_deref() != Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX) {
        return;
    }
    let Ok(Some(head)) = db
        .get_pr_status_snapshot(&candidate.work_item_id)
        .map(|snap| snap.and_then(|s| s.head_sha).filter(|sha| !sha.is_empty()))
    else {
        return;
    };
    let Ok(Some(delay_secs)) = db.merge_intent_review_retry_delay_secs(&intent.id, &head) else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let key = (db.path().to_owned(), intent.id, head);
    {
        let mut scheduled = SCHEDULED_REVIEW_FIX_RETRIES.lock().unwrap_or_else(|e| e.into_inner());
        if !scheduled.insert(key.clone()) {
            return;
        }
    }
    let bus = db.event_bus().clone();
    let pr_url = candidate.pr_url.clone();
    handle.spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
        SCHEDULED_REVIEW_FIX_RETRIES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        bus.publish(boss_event_bus::Event::PrReconcileRequested { pr_url });
    });
}

#[cfg(test)]
async fn settle(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
) -> anyhow::Result<Option<Settled>> {
    settle_with_delta_options(db, candidate, executor, review, None, SettleOptions::default()).await
}

#[cfg(test)]
async fn settle_with_options(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
    keep_minor_review_fix: bool,
) -> anyhow::Result<Option<Settled>> {
    settle_with_delta_options(
        db,
        candidate,
        executor,
        review,
        None,
        SettleOptions {
            auto_review_bounce: false,
            repair_return_to_ready: false,
            keep_minor_review_fix,
            delta_ai_review: false,
            review_wakeup: false,
        },
    )
    .await
}

#[cfg(test)]
async fn settle_with_delta_options(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    options: SettleOptions,
) -> anyhow::Result<Option<Settled>> {
    settle_with_remediation_options(
        db,
        candidate,
        executor,
        review,
        delta_review,
        RemediationSettleOptions {
            settle: options,
            remediation_diff_review: true,
        },
        false,
    )
    .await
}

/// Settle a human's standing merge request after a clean probe.
///
/// Auto-merge-intent consistency: once `merge_intents` carries provenance,
/// `origin = 'automatic'` rows must never enter repair or review-fix
/// continuation here; every head move revokes automatic authorization.
async fn settle_with_remediation_options(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    full_options: RemediationSettleOptions,
    background_coordinator_enabled: bool,
) -> anyhow::Result<Option<Settled>> {
    let options = full_options.settle;
    let remediation_diff_review = full_options.remediation_diff_review;
    let Some(intent) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
        return Ok(None);
    };
    // The waiting continuation owns this request until it submits or pauses it.
    if intent.reason.as_deref() == Some("waiting_for_checks") {
        return Ok(None);
    }
    if db.is_parked_or_assume_not(&candidate.work_item_id, "settle merge intent") {
        return Ok(None);
    }
    let (WorkItem::Task(task) | WorkItem::Chore(task)) =
        db.get_work_item_for_merge_readiness(&candidate.work_item_id)?
    else {
        return Ok(None);
    };
    // A Merge press on a queue-parked PR (or an unsettled Trunk refusal) claims
    // the request while deciding what the parked submission is waiting for.
    // While the in-process task is live, leave it alone; if the engine
    // restarted, the task was cancelled, or GitHub was UNKNOWN when Trunk
    // refused, recover it here once the PR is mergeable with no live conflict
    // resolution.
    if intent.reason.as_deref() == Some(crate::work::MERGE_INTENT_CLAIMED_REASON) {
        let claims = IN_FLIGHT_PARKED_CLAIMS.lock().unwrap_or_else(|e| e.into_inner());
        if claims.contains(&intent.id)
            || db
                .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
                .as_ref()
                .map(|i| &i.id)
                != Some(&intent.id)
        {
            return Ok(None);
        }
        if task.pr_mergeable_state.as_deref() != Some("mergeable") {
            return Ok(None);
        }
        if db
            .active_conflict_resolution_for_work_item(&candidate.work_item_id)?
            .is_some()
            || db.has_live_conflict_revision_for_pr(&candidate.pr_url)?
        {
            return Ok(None);
        }
        let parked_trunk = db
            .get_active_trunk_merge_intent(&candidate.work_item_id)?
            .filter(|trunk| {
                trunk.last_trunk_state.as_deref() == Some(crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
                    && trunk.pr_url == candidate.pr_url
            });
        if let Some(trunk) = parked_trunk.as_ref() {
            boss_engine_merge_poller::trunk_merge::mark_trunk_intent_awaiting_resubmit(
                db,
                &candidate.work_item_id,
                &[boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT],
            );
            let detail = boss_engine_merge_poller::trunk_merge::optimistic_pending_detail_json_for_task(
                db,
                &candidate.work_item_id,
                Some(&trunk.repo),
                Some(&trunk.target_branch),
            );
            if let Err(err) = db.set_task_merge_queue_state(&candidate.work_item_id, Some("queued"), Some(&detail)) {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "merge intent: could not show recovered Trunk resubmit as merging",
                );
            }
            let _ = db.release_merge_intent_claim(&intent.id)?;
            return Ok(Some(Settled::RecoveredParkedResubmit));
        }
        let _ = db.release_merge_intent_claim(&intent.id)?;
        return Ok(None);
    }
    if task.merge_queue_state.as_deref() == Some("resolving_conflicts")
        && (crate::merge_when_ready::conflict_continuation_refused(db, candidate)?
            || !db.unconfirmed_merge_revisions(&candidate.work_item_id)?.is_empty())
    {
        return Ok(None);
    }
    // Trunk's submission is parked when the queue rejects the PR for a
    // conflict, or once it is cancelled for a review-fix hold. It waits here,
    // and once nothing is resolving it and the PR reads mergeable it would
    // otherwise stay parked forever.
    let trunk = db.get_active_trunk_merge_intent(&candidate.work_item_id)?;
    let live_trunk_submission = trunk.is_some();
    let parked_trunk = trunk.filter(|trunk| {
        matches!(
            trunk.last_trunk_state.as_deref(),
            Some(crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT | crate::work::TRUNK_INTENT_HELD_CANCELLED)
        ) && trunk.pr_url == candidate.pr_url
    });
    let held_submission = parked_trunk
        .as_ref()
        .is_some_and(|trunk| trunk.last_trunk_state.as_deref() == Some(crate::work::TRUNK_INTENT_HELD_CANCELLED));
    let review_fix_settlement = db.merge_intent_review_fix_settlement_enabled().unwrap_or(true);
    let waiting_in_ready = db.review_waiting_on_person_in_ready().unwrap_or(true);
    let non_holding_question = task.operator_question.is_some() && !db.operator_question_holds_merge_intent(&task)?;
    let mut merge_task = task.clone();
    if non_holding_question {
        // Keep the question visible on the card, but let merge-intent settle
        // and bounce ignore a question projected solely from non-holding scope
        // decisions.
        merge_task.operator_question = None;
        if merge_task.review_section == Some(ReviewSection::NeedsAttention)
            && crate::work::would_be_ready_without_queue_rejection(&merge_task, waiting_in_ready)
        {
            merge_task.review_section = Some(ReviewSection::Ready);
        }
    }
    let allows_settle = review_section_allows_settle(&merge_task, review_fix_settlement, waiting_in_ready)
        || (parked_trunk.is_some()
            && crate::work::would_be_ready_without_queue_rejection(&merge_task, waiting_in_ready));
    let current_head = db
        .get_pr_status_snapshot(&candidate.work_item_id)?
        .and_then(|snapshot| snapshot.head_sha)
        .filter(|sha| !sha.is_empty());
    let head_moved = current_head.as_deref().is_some_and(|head| {
        intent
            .approved_head_sha
            .as_deref()
            .is_some_and(|approved| approved != head)
    });
    let bounce_may_apply = options.auto_review_bounce
        && !merge_task.has_in_progress_revision
        && delta_review.is_some()
        && bounce::automatic_bounce_ready(&merge_task)
        && head_moved;
    if !bounce_may_apply
        && !allows_settle
        && intent.reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    {
        observe_wait(db, &candidate.work_item_id, not_ready_wait_reason(&task));
        return Ok(None);
    }
    // Ready also holds deferred-conflict cards that are otherwise reviewable.
    // Settling a merge request still requires the PR to actually be mergeable.
    if task.pr_mergeable_state.as_deref() != Some("mergeable") {
        observe_wait(db, &candidate.work_item_id, "waiting_for_mergeability");
        return Ok(None);
    }
    // A submission that is still live owns what happens next: GitHub's
    // queue or armed auto-merge, or Trunk's resubmit after an eviction fix.
    // A Trunk submission parked for a conflict is the exception.
    if db
        .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .is_some()
        || (parked_trunk.is_none() && live_trunk_submission)
    {
        observe_wait(db, &candidate.work_item_id, "waiting_for_queue");
        return Ok(None);
    }
    // So does a stopped attempt whose GitHub auto-merge is still being
    // turned off: re-requesting now would race the disarm.
    if db.merge_disarm_pending(&candidate.work_item_id, &candidate.pr_url)? {
        observe_wait(db, &candidate.work_item_id, "waiting_for_auto_merge_disarm");
        return Ok(None);
    }
    let current_head = db
        .get_pr_status_snapshot(&candidate.work_item_id)?
        .and_then(|snapshot| snapshot.head_sha)
        .filter(|sha| !sha.is_empty());
    if db
        .active_ci_remediation_for_work_item(&candidate.work_item_id)?
        .is_some()
        || db
            .active_conflict_resolution_for_work_item(&candidate.work_item_id)?
            .is_some()
        || (parked_trunk.is_some() && db.has_live_conflict_revision_for_pr(&candidate.pr_url)?)
    {
        observe_wait(db, &candidate.work_item_id, "waiting_for_ci_or_conflict_resolution");
        return Ok(None);
    }
    let mut intent = intent;
    if db.reconcile_merge_intent_decisions_for_head(&candidate.work_item_id, current_head.as_deref())? {
        let Some(refreshed) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
            return Ok(None);
        };
        intent = refreshed;
    }
    if !db.design_plan_merge_signoff_allows_continuation(
        &candidate.work_item_id,
        &candidate.pr_url,
        current_head.as_deref(),
        background_coordinator_enabled,
    )? {
        db.clear_design_plan_merge_approval_logged(&candidate.work_item_id, "merge_intent continuation refused");
        let end = MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            detail: Some(
                "This design plan requires explicit Merge approval in Review for the current commit and plan."
                    .to_owned(),
            ),
            decided_head_sha: current_head,
        };
        return end_request(db, &intent, end, parked_trunk.as_ref());
    }

    // The bounce switch owns retries of reviews it admitted, independently of
    // the older semantic-delta switch. Turning it off stops new bounce batches.
    // A stale bounce after approval or a later head move must not redirect.
    let bounce_for_head = intent
        .head_bounce
        .as_ref()
        .filter(|bounce| current_head.as_deref() == Some(bounce.current_head.as_str()));
    let delta_ai_review = if bounce_for_head.is_some() {
        options.auto_review_bounce
    } else {
        options.delta_ai_review
    };
    let delta_review = delta_review.filter(|_| bounce_for_head.is_none() || options.auto_review_bounce);
    if !options.auto_review_bounce
        && intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
        && let Some(bounce) = bounce_for_head
    {
        let end = MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            detail: Some(format!(
                "{}\nAutomatic re-review is off. Review the current head, then request the merge again.",
                bounce.explanation()
            )),
            decided_head_sha: Some(bounce.current_head.clone()),
        };
        return end_request(db, &intent, end, parked_trunk.as_ref());
    }
    if options.auto_review_bounce
        && !task.has_in_progress_revision
        && let (Some(head), Some(dispatcher)) = (current_head.as_deref(), delta_review)
    {
        match bounce::reconcile(
            db,
            &intent,
            bounce::ReconcileInput {
                task: &merge_task,
                head,
                allows_settle,
            },
            review,
            dispatcher,
            full_options,
        )
        .await?
        {
            bounce::ReconcileOutcome::NotApplicable => {}
            bounce::ReconcileOutcome::ContinueWithCompletedReview => {
                let Some(refreshed) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
                    return Ok(Some(Settled::ReviewProgress));
                };
                intent = refreshed;
            }
            bounce::ReconcileOutcome::Settled(result) => {
                if matches!(result, Settled::Ended(_))
                    && let Some(parked) = parked_trunk.as_ref()
                {
                    db.retire_trunk_merge_intent(&parked.id, "cancelled")?;
                }
                return Ok(Some(result));
            }
        }
    }
    if !allows_settle && intent.reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW) {
        observe_wait(db, &candidate.work_item_id, not_ready_wait_reason(&task));
        return Ok(None);
    }
    if delta_ai_review
        && delta_review.is_some()
        && db.is_merge_intent_recoverable_diff_check_hold(&intent, current_head.as_deref())?
    {
        let head = current_head
            .as_deref()
            .expect("recoverable diff-check hold verified current head");
        let head_accounted = db.merge_intent_repaired_head(&intent, head)?
            || db.merge_intent_review_fix_head_accounted(&intent, head)?;
        if head_accounted && db.recover_owner_decision_to_delta_review(&intent.id, head)? {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                intent_id = %intent.id,
                head_sha = %head,
                "merge intent: recovered parked diff-check owner question into automatic delta AI review",
            );
            let Some(refreshed) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
                return Ok(None);
            };
            intent = refreshed;
        }
    }
    if db.is_merge_intent_awaiting_owner_decision(&intent.id, current_head.as_deref())? {
        return Ok(None);
    }
    if db.merge_intent_repair_pending(&intent)? {
        // An open findings revision is also a pending repair. Record the
        // specific wait before this earlier guard returns, so the verdict
        // wake's settlement is observable even before the delta-status check.
        if matches!(
            db.merge_intent_delta_findings_wait(&intent)?,
            MergeIntentDeltaFindingsWait::Waiting
        ) {
            observe_wait(db, &candidate.work_item_id, "waiting_for_review_findings_remediation");
        }
        return Ok(None);
    }
    if review_fix_settlement
        && let Some(head) = current_head.as_deref()
        && db.merge_intent_review_fix_skip_allowed(&intent, options.keep_minor_review_fix, options.delta_ai_review)
        && matches!(
            intent.reason.as_deref(),
            Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX | MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
        )
        && db.merge_intent_review_fix_head_accounted(&intent, head)?
        && db.current_head_has_noop_review_skip(&candidate.work_item_id, head)?
    {
        let approved = db.approve_merge_intent_after_trivial_review_fix_skip(
            &candidate.work_item_id,
            &candidate.pr_url,
            head,
            None,
            options.keep_minor_review_fix,
            options.delta_ai_review,
        )?;
        let Some(refreshed) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
            return Ok(Some(Settled::ReviewProgress));
        };
        intent = refreshed;
        if !approved
            && intent.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
            && db.review_skip_reason(&candidate.work_item_id, head)?.is_some()
        {
            // A recorded skip was refused by a concrete hold. Keep the request
            // active while the shared resolver displays the reason and next action.
            return Ok(None);
        }
        // Missing historical evidence falls through to diff assessment. Delta
        // review must also reconcile its batch even when shortcut approval refuses.
    }
    if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW) {
        if let Some(head) = current_head.as_deref() {
            let already_assessed =
                intent.decided_head_sha.as_deref() == Some(head) && db.merge_intent_repaired_head(&intent, head)?;
            let findings_head = db.merge_intent_review_fix_head_accounted(&intent, head)?;
            let delta_status = db.merge_intent_delta_review_status(&intent, head)?;
            // Completed findings may have been archived (dropped / followed
            // up) so they no longer account for the SHA; still inspect that
            // verdict. A later accounted repair is not already assessed and
            // falls through to decide() on the Repair path.
            if already_assessed
                || findings_head
                || matches!(delta_status, MergeIntentDeltaReviewStatus::CompletedWithFindings { .. })
            {
                match delta_status {
                    MergeIntentDeltaReviewStatus::InFlight { .. } => {
                        observe_wait(db, &candidate.work_item_id, "waiting_for_review");
                        return Ok(None);
                    }
                    MergeIntentDeltaReviewStatus::CompletedClean { .. } => {
                        if db.approve_merge_intent_after_delta_review(&intent.id, head)? {
                            let Some(refreshed) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
                            else {
                                return Ok(Some(Settled::ReviewProgress));
                            };
                            intent = refreshed;
                        } else if db.merge_intent_scope_hold_vetoes_approval(&intent.work_item_id)? {
                            // Falling through would request a repair review of
                            // this already reviewed head.
                            observe_wait(db, &candidate.work_item_id, "waiting_for_review_findings_remediation");
                            return Ok(None);
                        }
                    }
                    MergeIntentDeltaReviewStatus::CompletedWithFindings { .. } => {
                        match db.merge_intent_delta_findings_wait(&intent)? {
                            MergeIntentDeltaFindingsWait::Waiting => {
                                observe_wait(db, &candidate.work_item_id, "waiting_for_review_findings_remediation");
                                return Ok(None);
                            }
                            MergeIntentDeltaFindingsWait::Unresolved => {
                                db.report_merge_intent_delta_review_failure(
                                    &intent.id,
                                    &format!(
                                        "Automatic repair review found issues that were not addressed on commit {head}. Open the review findings and address them, then request the merge again."
                                    ),
                                )?;
                                return Ok(None);
                            }
                            MergeIntentDeltaFindingsWait::AllNonBlocking => {
                                if db.approve_merge_intent_after_delta_review(&intent.id, head)? {
                                    let Some(refreshed) =
                                        db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
                                    else {
                                        return Ok(Some(Settled::ReviewProgress));
                                    };
                                    intent = refreshed;
                                } else {
                                    db.report_merge_intent_delta_review_failure(
                                        &intent.id,
                                        &format!(
                                            "Automatic repair review found issues that were not addressed on commit {head}. Open the review findings and address them, then request the merge again."
                                        ),
                                    )?;
                                    return Ok(None);
                                }
                            }
                        }
                    }
                    MergeIntentDeltaReviewStatus::Failed { batch_id, attempts } => {
                        if delta_ai_review && let Some(dispatcher) = delta_review {
                            if attempts >= MAX_DELTA_REVIEW_DISPATCH_ATTEMPTS {
                                db.report_merge_intent_delta_review_failure(&intent.id, &format!(
                                "Automatic repair review failed after {attempts} batches on commit {head}; last batch: {batch_id}. Restore review after resolving the review failure."
                            ))?;
                                return Ok(None);
                            }
                            return Ok(
                                match continuation::dispatch_delta_review_for_head(
                                    db,
                                    &intent,
                                    head,
                                    dispatcher,
                                    options.review_wakeup,
                                )
                                .await?
                                {
                                    continuation::Assessment::Unchanged => None,
                                    _ => Some(Settled::ReviewProgress),
                                },
                            );
                        }
                    }
                    MergeIntentDeltaReviewStatus::NotDispatched => {
                        if delta_ai_review && let Some(dispatcher) = delta_review {
                            let head_accounted = db.merge_intent_repaired_head(&intent, head)?
                                || db.merge_intent_review_fix_head_accounted(&intent, head)?;
                            if head_accounted {
                                return Ok(
                                    match continuation::dispatch_delta_review_for_head(
                                        db,
                                        &intent,
                                        head,
                                        dispatcher,
                                        options.review_wakeup,
                                    )
                                    .await?
                                    {
                                        continuation::Assessment::Unchanged => None,
                                        _ => Some(Settled::ReviewProgress),
                                    },
                                );
                            }
                        }
                    }
                }
            }
        } else {
            observe_wait(db, &candidate.work_item_id, "waiting_for_review");
            return Ok(None);
        }
    }
    let revision_generation = db.merge_intent_revision_generation(&intent.work_item_id)?;
    let facts = Facts::builder()
        .remediation(db.merge_intent_remediation(&intent)?)
        .head_accounted_for(match current_head.as_deref() {
            Some(head) => {
                db.merge_intent_repaired_head(&intent, head)?
                    || db.merge_intent_review_fix_head_accounted(&intent, head)?
            }
            None => false,
        })
        .head_reapproved(match current_head.as_deref() {
            Some(head) => db.merge_intent_head_reapproved(&intent, head)?,
            None => false,
        })
        .can_remerge(merges_directly(db, &candidate.product_id))
        .held_submission(held_submission)
        .keep_minor_review_fix(options.keep_minor_review_fix)
        .build();
    match decide(&intent, current_head.as_deref(), facts) {
        Outcome::Wait => {
            observe_wait(db, &candidate.work_item_id, "waiting_for_ci_fix");
            Ok(None)
        }
        Outcome::AskOwner { head, cause, detail } => {
            if db.is_merge_intent_awaiting_owner_decision(&intent.id, head.as_deref())? {
                return Ok(None);
            }
            forget_unanswered_remerges(&intent.id);
            let held = db.hold_merge_intent_for_owner_decision(&intent.id, head.as_deref(), cause, &detail, false)?;
            Ok(held.then_some(Settled::ReviewProgress))
        }
        Outcome::Return(end)
            if end.reason == MERGE_INTENT_REASON_ATTEMPT_ENDED && parked_trunk.is_some() && !held_submission =>
        {
            // The queue rejected this head for a conflict and nothing has
            // resolved it. That is owed to the request, not the end of it.
            let report = ConflictReport {
                source: ConflictSource::TrunkQueueEviction,
                work_item_id: &candidate.work_item_id,
                pr_url: &candidate.pr_url,
                base_branch: parked_trunk.as_ref().map(|trunk| trunk.target_branch.as_str()),
                head_sha: current_head.as_deref(),
            };
            if let ConflictReportOutcome::Owed { card_changed } = report_conflict(db, &report)? {
                return Ok(card_changed.then_some(Settled::ConflictHandedOff));
            }
            end_request(db, &intent, end, parked_trunk.as_ref())
        }
        Outcome::Return(mut end) => {
            if end.reason == MERGE_INTENT_REASON_NON_REMEDIATION_REVISION
                && let Ok(ctx) = db.merge_intent_review_fix_context(&intent)
                && let Some(name) = ctx.latest_revision_name
            {
                end.detail = Some(format!(
                    "Merge request ended: the automatic review asked for changes after the merge was requested. The revision that ended this request was “{name}”. Review the result, then merge again."
                ));
            }
            if end.reason == MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION
                && let Some(head) = current_head.as_deref()
            {
                name_missing_repair_evidence(db, &intent, head, &mut end);
            }
            end_request(db, &intent, end, parked_trunk.as_ref())
        }
        Outcome::Remerge { head, basis } => {
            if intent.approved_head_sha.as_deref() != Some(&head) {
                let assessment = match basis {
                    RemergeBasis::ReviewFix => continuation::assess_review_fix(db, &intent, &head, review).await?,
                    RemergeBasis::Repair | RemergeBasis::Unchanged => {
                        continuation::assess(
                            db,
                            &intent,
                            &head,
                            review,
                            delta_ai_review.then_some(delta_review).flatten(),
                            RemediationSettleOptions {
                                settle: options,
                                remediation_diff_review,
                            },
                        )
                        .await?
                    }
                };
                match assessment {
                    continuation::Assessment::Approved => {}
                    continuation::Assessment::Progress => return Ok(Some(Settled::ReviewProgress)),
                    continuation::Assessment::Unchanged => return Ok(None),
                }
            } else if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
                && !db.record_merge_intent_review_fix_continued(
                    &intent.id,
                    &head,
                    "No authored changes were introduced after the approved head.",
                    revision_generation,
                )?
            {
                return Ok(Some(Settled::ReviewProgress));
            }
            // Assessment awaits external work. Recheck authorization and pending
            // revisions immediately before handing the checked head to merging.
            let Some(current) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
                return Ok(Some(Settled::ReviewProgress));
            };
            if current.id != intent.id
                || current.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
                || db.merge_intent_repair_pending(&current)?
            {
                return Ok(Some(Settled::ReviewProgress));
            }
            if !facts.can_remerge {
                if let Some(trunk) = parked_trunk.as_ref() {
                    let requeued = requeue_parked_submission(db, &candidate.work_item_id, trunk)?;
                    return Ok(requeued.then_some(Settled::RecoveredParkedResubmit));
                }
                let end = MergeIntentEnd {
                    status: MERGE_INTENT_LAPSED,
                    reason: MERGE_INTENT_REASON_ATTEMPT_ENDED,
                    detail: Some("Merge again to retry: the repair preserves the approved changes, but no queue submission remains.".into()),
                    decided_head_sha: Some(head),
                };
                return Ok(db.end_merge_intent(&intent.id, &end)?.then_some(Settled::Ended(end)));
            }
            remerge(db, candidate, executor, &intent, head, basis).await
        }
    }
}

/// Have the poller submit a parked Trunk submission again, and show the card
/// as queued. Does neither, returning `false`, if the submission changed since
/// it was read: a new hold or a withdrawal owns it now.
fn requeue_parked_submission(
    db: &WorkDb,
    work_item_id: &str,
    trunk: &crate::work::TrunkMergeIntent,
) -> anyhow::Result<bool> {
    let marked = db.mark_active_trunk_intent_awaiting_resubmit(
        work_item_id,
        &[
            crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
            crate::work::TRUNK_INTENT_HELD_CANCELLED,
        ],
    )?;
    if marked {
        let detail = boss_engine_merge_poller::trunk_merge::optimistic_pending_detail_json_for_task(
            db,
            work_item_id,
            Some(&trunk.repo),
            Some(&trunk.target_branch),
        );
        db.set_task_merge_queue_state(work_item_id, Some("queued"), Some(&detail))?;
    }
    Ok(marked)
}

fn end_request(
    db: &WorkDb,
    intent: &MergeIntent,
    end: MergeIntentEnd,
    parked_trunk: Option<&crate::work::TrunkMergeIntent>,
) -> anyhow::Result<Option<Settled>> {
    forget_unanswered_remerges(&intent.id);
    let ended = db.end_merge_intent(&intent.id, &end)?;
    if ended && let Some(parked) = parked_trunk {
        // The request is over, so the parked submission has nothing left to
        // wait for. Dropping it lets the next Merge press submit the PR to
        // the queue afresh.
        db.retire_trunk_merge_intent(&parked.id, "cancelled")?;
    }
    Ok(ended.then_some(Settled::Ended(end)))
}

fn not_ready_wait_reason(task: &Task) -> &'static str {
    match task.blocked_reason.as_deref() {
        Some("merge_conflict") => "waiting_for_conflict_resolution",
        Some("ci_failure" | "ci_failure_exhausted") => "waiting_for_ci_fix",
        _ if task.ci_required_state.as_deref() == Some("in_progress") => "waiting_for_ci",
        _ => "waiting_for_review",
    }
}

fn observe_wait(db: &WorkDb, work_item_id: &str, reason: &str) {
    if let Err(err) = db.record_merge_observation(
        work_item_id,
        MergeLedgerEvent::Deferred,
        reason,
        ("engine", "engine_internal", "merge_intent::settle"),
    ) {
        tracing::warn!(?err, work_item_id, "could not record merge deferral");
    }
}

/// Whether the product's merges go straight to GitHub. An unreadable product
/// or an unknown mechanism is not a reason to request a merge.
fn merges_directly(db: &WorkDb, product_id: &str) -> bool {
    match db.get_product(product_id) {
        Ok(Some(product)) => matches!(
            MergeMechanism::parse(product.merge_mechanism.as_deref()),
            Ok(MergeMechanism::Direct)
        ),
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                product_id,
                ?err,
                "merge intent: could not read the product's merge mechanism"
            );
            false
        }
    }
}

/// What became of a standing request's submit attempt.
#[derive(Debug)]
enum StandingSubmit {
    Submitted(DirectMergeSuccess),
    HeldForBaseUpdate,
}

/// Submit `head` through the same executor path a repair remerge uses. The
/// caller owns the surrounding policy: repair resubmission, queue-failure
/// requeue, or any other standing-request continuation.
async fn submit_merge_request_at_head(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    head: &str,
    basis: &str,
) -> anyhow::Result<StandingSubmit> {
    // An old base is brought up to date first; the request keeps waiting.
    if executor.hold_before_submit(candidate, head).await {
        return Ok(StandingSubmit::HeldForBaseUpdate);
    }
    Ok(StandingSubmit::Submitted(
        submit_head_now(db, candidate, executor, head, basis).await?,
    ))
}

/// Submit `head` without consulting `hold_before_submit`. Queue-failure
/// requeue uses this so the failed head goes back unchanged.
async fn submit_head_now(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    head: &str,
    basis: &str,
) -> anyhow::Result<DirectMergeSuccess> {
    db.observe_merge_lifecycle(&candidate.work_item_id, MergeLedgerEvent::MergeAttempted, basis);
    executor.execute_matching_head(&candidate.pr_url, Some(head)).await
}

/// Put the head of a failed merge-queue construction back into the queue once,
/// under the person's still-active merge request.
///
/// `NoActiveRequest` means there is nothing safe to submit. An error means
/// GitHub was called and did not accept, or an accepted merge could not be
/// recorded, so the caller must fall back to the ordinary repair path without
/// leaving the PR stranded.
pub(crate) async fn requeue_after_queue_failure(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    head: &str,
) -> anyhow::Result<boss_engine_merge_poller::queue_ci_contract::QueueRequeueSubmission> {
    use boss_engine_merge_poller::queue_ci_contract::QueueRequeueSubmission;
    let Some(intent) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
        return Ok(QueueRequeueSubmission::NoActiveRequest);
    };
    if db.active_merge_intent_is_requested_by_person(&candidate.work_item_id, &candidate.pr_url)? != Some(true) {
        return Ok(QueueRequeueSubmission::NoActiveRequest);
    }
    // Capture the GitHub submission this request already owns so a failed
    // rearm after GitHub accepts can disarm that row instead of treating it
    // as a newer request that should keep the merge armed.
    let prior_github = db
        .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .map(|github| github.id);
    let result = submit_head_now(db, candidate, executor, head, "merge_queue_requeue").await;
    let _failure = result.as_ref().err().map(|err| {
        crate::merge_when_ready::FailedMergeObservation::new(
            db,
            candidate,
            err,
            Some(head),
            "merge_queue_requeue_error",
        )
    });
    let accepted = result?;
    match db.record_merge_queue_requeue_rearm(&intent.id, &accepted.head_sha) {
        Ok(MergeIntentRearm::Recorded { .. } | MergeIntentRearm::Superseded) => Ok(QueueRequeueSubmission::Submitted),
        Ok(MergeIntentRearm::Ended) => {
            // The request ended while GitHub was being called. Do not leave
            // an untracked queue entry behind, and do not report a requeue.
            db.record_unrecorded_merge_disarm(
                &candidate.work_item_id,
                &candidate.pr_url,
                &accepted.head_sha,
                prior_github.as_deref(),
            )?;
            Ok(QueueRequeueSubmission::RequestEnded)
        }
        Err(err) => {
            if let Err(disarm_err) = db.record_unrecorded_merge_disarm(
                &candidate.work_item_id,
                &candidate.pr_url,
                &accepted.head_sha,
                prior_github.as_deref(),
            ) {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    ?disarm_err,
                    "merge intent: could not record a disarm after an unrecorded merge-queue requeue",
                );
            }
            Err(err)
        }
    }
}

/// Request the merge again for a request that still stands, pinned to the
/// head that was just checked, and record the submission against it.
async fn remerge(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    intent: &MergeIntent,
    head: String,
    basis: RemergeBasis,
) -> anyhow::Result<Option<Settled>> {
    let resolving = db.merge_conflict_resolution_requested(&candidate.work_item_id, &candidate.pr_url)?;
    let attempt_id = if resolving {
        db.latest_conflict_attempt_for_work_item(&candidate.work_item_id)?
            .map(|attempt| attempt.id)
    } else {
        None
    };
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if merge_transient_retry_enabled() && !db.merge_retry_due(&intent.id, now)? {
        return Ok(None);
    }
    // An old base is brought up to date first; the request keeps waiting.
    let result = match submit_merge_request_at_head(db, candidate, executor, &head, basis.as_str()).await {
        Ok(StandingSubmit::Submitted(accepted)) => Ok(accepted),
        Ok(StandingSubmit::HeldForBaseUpdate) => return Ok(None),
        Err(err) => Err(err),
    };
    let _failure = result.as_ref().err().map(|err| {
        crate::merge_when_ready::FailedMergeObservation::new(db, candidate, err, Some(&head), "remerge_error")
    });
    if let Err(err) = &result
        && is_merge_conflict(err)
    {
        let report = ConflictReport {
            source: ConflictSource::MergeRetryRefused,
            work_item_id: &candidate.work_item_id,
            pr_url: &candidate.pr_url,
            base_branch: None,
            head_sha: Some(&head),
        };
        if let ConflictReportOutcome::Owed { card_changed } = report_conflict(db, &report)? {
            forget_unanswered_remerges(&intent.id);
            return Ok(card_changed.then_some(Settled::ConflictHandedOff));
        }
    }
    let accepted = match result {
        Ok(accepted) => accepted,
        Err(err) if resolving && is_merge_conflict(&err) => {
            forget_unanswered_remerges(&intent.id);
            crate::merge_when_ready::note_conflict_continuation_refusal(
                &candidate.work_item_id,
                Some(intent.id.clone()),
                attempt_id,
            );
            return Ok(None);
        }
        Err(err) if resolving && (err.is::<WaitingForChecks>() || err.is::<MergeabilityUnsettled>()) => {
            forget_unanswered_remerges(&intent.id);
            return Ok(None);
        }
        Err(err) if err.downcast_ref::<MergeNotAnswered>().is_some() && merge_transient_retry_enabled() => {
            let error = err.downcast_ref::<MergeNotAnswered>().expect("typed temporary error");
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                head_sha = %head,
                error = %error,
                "merge intent: GitHub did not answer the merge requested again for a standing request",
            );
            if schedule_merge_retry(db, &intent.id, error, now)? {
                return Ok(Some(Settled::RetryScheduled));
            }
            forget_unanswered_remerges(&intent.id);
            let end = MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED,
                detail: Some(format!(
                    "Merge paused: {} after six attempts. Merge again to retry.",
                    error.retry_reason()
                )),
                decided_head_sha: Some(head.clone()),
            };
            let settled = db.end_merge_intent(&intent.id, &end)?.then_some(Settled::Ended(end));
            return Ok(settled);
        }
        Err(err) if err.downcast_ref::<MergeNotAnswered>().is_some() => {
            // Kill switch off: restore the pre-retry in-memory allowance so an
            // outage does not lapse the request on the first unanswered attempt.
            let message = format!("{err:#}");
            let tries = note_unanswered_remerge(db, intent);
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                head_sha = %head,
                error = %message,
                tries,
                "merge intent: GitHub did not answer the merge requested again for a standing request",
            );
            if tries < MAX_UNANSWERED_REMERGES {
                return Ok(None);
            }
            forget_unanswered_remerges(&intent.id);
            let end = MergeIntentEnd {
                status: MERGE_INTENT_LAPSED,
                reason: MERGE_INTENT_REASON_REMERGE_UNANSWERED,
                detail: Some(format!(
                    "Merge again when ready: GitHub did not answer {tries} automatic requests to merge at {} ({}).",
                    short(&head),
                    first_line(&message)
                )),
                decided_head_sha: Some(head.clone()),
            };
            let settled = db.end_merge_intent(&intent.id, &end)?.then_some(Settled::Ended(end));
            return Ok(settled);
        }
        Err(err) => {
            forget_unanswered_remerges(&intent.id);
            // GitHub's answer is the reason; the card shows its first line.
            let message = format!("{err:#}");
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                head_sha = %head,
                error = %message,
                "merge intent: GitHub refused the merge requested again for a standing request",
            );
            let end = MergeIntentEnd {
                status: MERGE_INTENT_LAPSED,
                reason: MERGE_INTENT_REASON_REMERGE_REFUSED,
                detail: Some(format!(
                    "Merge again when ready: GitHub refused the automatic merge at {} ({}).",
                    short(&head),
                    first_line(&message)
                )),
                decided_head_sha: Some(head.clone()),
            };
            let settled = db.end_merge_intent(&intent.id, &end)?.then_some(Settled::Ended(end));
            return Ok(settled);
        }
    };
    forget_unanswered_remerges(&intent.id);
    match db.record_merge_intent_rearm(&intent.id, &accepted.head_sha) {
        Ok(MergeIntentRearm::Recorded { automatic_merges }) => Ok(Some(Settled::Remerged {
            head: accepted.head_sha,
            basis,
            automatic_merges,
        })),
        Ok(MergeIntentRearm::Superseded) => {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "merge intent: a newer merge request replaced the one being re-requested; it owns the merge",
            );
            Ok(None)
        }
        Ok(MergeIntentRearm::Ended) => {
            // Nobody is asking for the merge GitHub just accepted: have the
            // poller turn it off rather than leave it armed and untracked.
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                head_sha = %accepted.head_sha,
                "merge intent: the request ended while the merge was being requested again; turning it off",
            );
            db.record_unrecorded_merge_disarm(&candidate.work_item_id, &candidate.pr_url, &accepted.head_sha, None)?;
            Ok(None)
        }
        Err(err) => {
            if let Err(disarm_err) =
                db.record_unrecorded_merge_disarm(&candidate.work_item_id, &candidate.pr_url, &accepted.head_sha, None)
            {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    ?disarm_err,
                    "merge intent: could not record a disarm obligation after an unrecorded merge",
                );
            }
            Err(err)
        }
    }
}

/// The first line of `message`, shortened to fit a card.
fn first_line(message: &str) -> String {
    const MAX: usize = 120;
    let line = message.lines().next().unwrap_or(message).trim();
    match line.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}

#[path = "merge_intent_continuation.rs"]
mod continuation;

#[cfg(test)]
#[path = "merge_intent_background_test_support.rs"]
mod background_test_support;

#[cfg(test)]
#[path = "merge_intent_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "merge_intent_review_fix_tests.rs"]
mod review_fix_tests;

#[cfg(test)]
#[path = "merge_intent_delta_review_tests.rs"]
mod delta_review_tests;

#[path = "merge_intent_bounce.rs"]
mod bounce;

#[cfg(test)]
#[path = "merge_intent_remediation_review_tests.rs"]
mod remediation_review_tests;
