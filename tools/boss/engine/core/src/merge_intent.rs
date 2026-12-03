//! What a standing merge request means once its item can be merged again.
//!
//! A merge request outlives the attempt it started (see
//! `boss_work_db::merge_intent` for what records and ends one, and
//! `tools/boss/docs/merge-intent.md` for the lifecycle). When that attempt
//! has ended, whatever ended it has been fixed, and the card is back in
//! Review's Ready section, [`settle_after_clean_probe`] decides what the
//! request is now worth.
//!
//! The request sticks. If the PR is still the one that was approved, or the
//! engine's own conflict and CI fixes are all that changed it and the
//! automatic review cleared the result, the merge is requested again on the
//! head that was checked ([`Outcome::Remerge`]). Otherwise the request ends
//! with a sentence the card shows ([`Outcome::Return`]). A judgement that is
//! missing, failed or unsure is not approval: it returns the card to Review
//! with the reason. Nothing here requests a merge without a standing
//! request, and one request is re-requested at most [`MAX_AUTOMATIC_MERGES`]
//! times.

use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::{
    MERGE_INTENT_LAPSED, MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_ATTEMPT_ENDED,
    MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION, MERGE_INTENT_REASON_NO_DECISION,
    MERGE_INTENT_REASON_REMERGE_LIMIT, MERGE_INTENT_REASON_REMERGE_REFUSED, MERGE_INTENT_REASON_REMERGE_UNANSWERED,
    MergeIntent, ReviewSection, Task, WorkItem,
};

use crate::merge_mechanism::MergeMechanism;
use crate::merge_when_ready::{DirectMergeExecutor, MergeNotAnswered};
use crate::work::{
    MergeIntentEnd, MergeIntentRearm, MergeIntentRemediation, MergeIntentReviewClearance, PendingMergeCheck, WorkDb,
};

/// How many times the engine requests the merge again under one request
/// before it stops and asks a person to look. Each automatic fix is already
/// bounded by its own budget; this bounds a merge that keeps being accepted
/// and keeps not completing.
pub(crate) const MAX_AUTOMATIC_MERGES: i64 = 3;

/// How many settles in a row may find GitHub unreachable before the request
/// ends. A momentary outage must not cancel a person's Merge click; an
/// outage that outlasts this many settles is reported as what it is.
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
static UNANSWERED_REMERGES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, UnansweredRemerges>>,
> = std::sync::LazyLock::new(Default::default);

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
    /// Automatic fixes moved the head, and what they changed was below the
    /// review gate's threshold for reviewing a push at all: a pure rebase, or
    /// an empty or trivial diff.
    FixBelowReviewThreshold,
    /// Automatic fixes changed the PR, and the automatic review of the
    /// resulting head finished with no findings.
    FixReviewedClean,
}

impl RemergeBasis {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "pr_unchanged",
            Self::FixBelowReviewThreshold => "fix_below_review_threshold",
            Self::FixReviewedClean => "fix_reviewed_clean",
        }
    }
}

/// What to do with a standing request whose item is mergeable again.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// A fix the engine owes has not started yet. Look again next probe.
    Wait,
    /// The request still stands: request the merge again, pinned to `head`.
    Remerge { head: String, basis: RemergeBasis },
    /// The request ends and the card stays in Review with this explanation.
    Return(MergeIntentEnd),
}

/// What the engine holds about the item when it decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Facts {
    /// The fixes it started since the merge was requested.
    remediation: MergeIntentRemediation,
    /// What the automatic review concluded about the current head.
    review: MergeIntentReviewClearance,
    /// The fixes that succeeded account for every step from the approved
    /// head to the current one, so the head moved by the engine's own hand.
    /// A fix that was started is not enough: a failed attempt, or a push
    /// beside a successful one, leaves a step nothing accounts for.
    head_accounted_for: bool,
    /// The product merges through GitHub directly, so the engine can request
    /// the merge again. A Trunk product is resubmitted by its own standing
    /// submission; once that has ended there is nothing here to resubmit it.
    can_remerge: bool,
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// How long the engine waits for a CI-fix attempt to be minted after a
/// failed-checks dequeue before treating the obligation as abandoned.
/// Rebounce is expected on the same sweep as the dequeue; ten minutes
/// covers a deferred mint while a rebase or conflict resolution finishes.
pub(crate) const FIX_OWED_GIVE_UP_AFTER_SECS: i64 = 10 * 60;

/// Decide from what the engine holds: the approved head, the head it last
/// probed, the fixes it started in between, and what the automatic review
/// made of the result.
fn decide(intent: &MergeIntent, current_head: Option<&str>, facts: Facts) -> Outcome {
    let remediation = facts.remediation;
    if remediation.fix_owed {
        // Age of the unfulfilled obligation alone: an earlier, unrelated CI
        // attempt does not satisfy it, and one for this obligation would have
        // cleared `fix_owed`.
        let stale = remediation
            .fix_owed_age_secs
            .is_some_and(|age| age >= FIX_OWED_GIVE_UP_AFTER_SECS);
        if stale {
            return Outcome::Return(MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_NO_DECISION,
                detail: Some(
                    "Review before merging again: the merge left the queue on failed checks and no CI fix was started."
                        .to_owned(),
                ),
                decided_head_sha: current_head.map(str::to_owned),
            });
        }
        return Outcome::Wait;
    }
    let (Some(approved), Some(current)) = (intent.approved_head_sha.as_deref(), current_head) else {
        // Without both heads nothing can be shown to be unchanged.
        return Outcome::Return(MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_NO_DECISION,
            detail: Some(
                "Review before merging again: the merge ended and the PR could not be confirmed unchanged.".to_owned(),
            ),
            decided_head_sha: current_head.map(str::to_owned),
        });
    };
    let unchanged = approved == current;
    let started = match (remediation.ci_fixes > 0, remediation.conflict_resolutions > 0) {
        (true, true) => Some("automatic CI and conflict fixes changed the PR"),
        (true, false) => Some("an automatic CI fix changed the PR"),
        (false, true) => Some("an automatic conflict fix changed the PR"),
        (false, false) => None,
    };
    let fixes = started.filter(|_| facts.head_accounted_for);
    // The request sticks when the PR is what was approved, or when only the
    // engine's own fixes changed it and the automatic review cleared the
    // result. A head that moved with no fix to account for it never does.
    let basis = if unchanged {
        Some(RemergeBasis::Unchanged)
    } else if fixes.is_some() {
        match facts.review {
            MergeIntentReviewClearance::ReviewedClean => Some(RemergeBasis::FixReviewedClean),
            MergeIntentReviewClearance::NothingToReview => Some(RemergeBasis::FixBelowReviewThreshold),
            MergeIntentReviewClearance::NotCleared => None,
        }
    } else {
        None
    };
    if let Some(basis) = basis.filter(|_| facts.can_remerge) {
        if intent.automatic_merges >= MAX_AUTOMATIC_MERGES {
            return Outcome::Return(MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_REMERGE_LIMIT,
                detail: Some(format!(
                    "Review before merging again: the merge was requested again automatically {MAX_AUTOMATIC_MERGES} times and has not completed."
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
    let (reason, detail) = match fixes {
        None if started.is_some() => (
            MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            format!("Review before merging again: the PR changed beyond what the automatic fixes account for {heads}."),
        ),
        None => (
            MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            format!("Review before merging again: the PR changed without an automatic fix {heads}."),
        ),
        // Only an uncleared review stops a product that could be re-merged.
        Some(what) if facts.can_remerge => (
            MERGE_INTENT_REASON_NO_DECISION,
            format!("Review before merging again: {what} {heads} and the automatic review has not cleared the result."),
        ),
        Some(what) => (
            MERGE_INTENT_REASON_NO_DECISION,
            format!("Review before merging again: {what} {heads}."),
        ),
    };
    Outcome::Return(MergeIntentEnd {
        status: MERGE_INTENT_NEEDS_REVIEW,
        reason,
        detail: Some(detail),
        decided_head_sha: Some(current.to_owned()),
    })
}

/// What settling a request did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Settled {
    /// The request ended and the card stays in Review.
    Ended(MergeIntentEnd),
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
///
/// A GitHub merge-queue eviction keeps a `queue_rejected_*` badge on the
/// standing request, which `classify_review_section` places in Blocked even
/// after the PR is mergeable and green again. Settling still has to run in
/// that window or the request never ends as `needs_review`. The exception is
/// "the card would be Ready if the queue-rejection label were absent": AI
/// review, in-progress revisions, failed CI and other Ready gates stay in
/// one place. Other Blocked reasons still skip settle.
fn review_section_allows_settle(task: &Task) -> bool {
    match task.review_section {
        Some(ReviewSection::Ready) => true,
        Some(ReviewSection::Blocked)
            if task
                .merge_blocking_state
                .as_ref()
                .is_some_and(|state| state.blocks_review_progress())
                && crate::work::would_be_ready_without_queue_rejection(task) =>
        {
            true
        }
        _ => false,
    }
}

///
/// `executor` requests the merge again when the request still stands. It is
/// the executor the Merge button uses, so a re-request is the same GitHub
/// call a person's click makes, pinned to the head that was checked here.
pub async fn settle_after_clean_probe(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
) {
    match settle(db, candidate, executor).await {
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
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "merge_intent_remerged")
                .await;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(?err, work_item_id = %candidate.work_item_id, "merge intent: could not settle the standing merge request")
        }
    }
}

async fn settle(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
) -> anyhow::Result<Option<Settled>> {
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
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&candidate.work_item_id)? else {
        return Ok(None);
    };
    if !review_section_allows_settle(&task) {
        return Ok(None);
    }
    // Ready also holds deferred-conflict cards that are otherwise reviewable.
    // Settling a merge request still requires the PR to actually be mergeable.
    if task.pr_mergeable_state.as_deref() != Some("mergeable") {
        return Ok(None);
    }
    // A submission that is still live owns what happens next: GitHub's
    // queue or armed auto-merge, or Trunk's resubmit after an eviction fix.
    if db
        .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .is_some()
        || db.get_active_trunk_merge_intent(&candidate.work_item_id)?.is_some()
    {
        return Ok(None);
    }
    // So does a stopped attempt whose GitHub auto-merge is still being
    // turned off: re-requesting now would race the disarm.
    if db.merge_disarm_pending(&candidate.work_item_id, &candidate.pr_url)? {
        return Ok(None);
    }
    if db
        .active_ci_remediation_for_work_item(&candidate.work_item_id)?
        .is_some()
        || db
            .active_conflict_resolution_for_work_item(&candidate.work_item_id)?
            .is_some()
    {
        return Ok(None);
    }
    let current_head = db
        .get_pr_status_snapshot(&candidate.work_item_id)?
        .and_then(|snapshot| snapshot.head_sha)
        .filter(|sha| !sha.is_empty());
    let chain = db.merge_intent_head_chain(&intent, current_head.as_deref())?;
    let facts = Facts {
        remediation: db.merge_intent_remediation(&intent)?,
        review: db.merge_intent_review_clearance(&candidate.work_item_id, chain.as_deref())?,
        head_accounted_for: chain.is_some(),
        can_remerge: merges_directly(db, &candidate.product_id),
    };
    match decide(&intent, current_head.as_deref(), facts) {
        Outcome::Wait => Ok(None),
        Outcome::Return(end) => {
            forget_unanswered_remerges(&intent.id);
            Ok(db.end_merge_intent(&intent.id, &end)?.then_some(Settled::Ended(end)))
        }
        Outcome::Remerge { head, basis } => remerge(db, candidate, executor, &intent, head, basis).await,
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
    let accepted = match executor.execute_matching_head(&candidate.pr_url, Some(&head)).await {
        Ok(accepted) => accepted,
        Err(err) if err.downcast_ref::<MergeNotAnswered>().is_some() => {
            // No answer is not a refusal: the request stands and the next
            // settle asks again, until the outage has outlasted the bound.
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
                decided_head_sha: Some(head),
            };
            return Ok(db.end_merge_intent(&intent.id, &end)?.then_some(Settled::Ended(end)));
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
                decided_head_sha: Some(head),
            };
            return Ok(db.end_merge_intent(&intent.id, &end)?.then_some(Settled::Ended(end)));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge_when_ready::{DirectMergeSuccess, MergeNotAnswered};
    use crate::work::{
        AI_REVIEW_STATE_NOT_REVIEWED, AI_REVIEW_STATE_REVIEW_QUEUED, AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS,
        AI_REVIEW_STATE_REVIEWING, CiRemediationInsertInput, ConflictResolutionInsertInput, CreateExecutionInput,
        CreateRevisionInput, ExecutionStatus, FakePrStateChecker, GithubMergeIntentInsertInput, PrOpenState,
        PrPollStateInput, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
        REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP, ReviewVerdictInput, WorkItemPatch,
        WorkerPrCompletionTarget,
    };
    use MergeIntentReviewClearance::{NotCleared, NothingToReview, ReviewedClean};
    use async_trait::async_trait;
    use boss_execution_contracts::NoopExecutionPublisher;
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, ExecutionKind, MERGE_BLOCKING_KIND_CONFLICT,
        MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_INTENT_ACTIVE, MERGE_INTENT_INVALIDATED, MERGE_INTENT_NEEDS_REVIEW,
        MERGE_INTENT_REASON_NO_DECISION, MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
        MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, ProposalKind, ProposalState, QueueCiEvidence, QueueCiRun,
        RunDoneOutcome, RunDoneProposalPayload, WorkExecution,
    };
    use boss_work_db::test_support::TraceLog;
    use std::sync::Mutex;

    const PR: &str = "https://github.com/example/repo/pull/42";
    const APPROVED: &str = "aaaaaaa1111111111111111111111111111111aa";
    const FIXED: &str = "bbbbbbb2222222222222222222222222222222bb";
    const RESOLVED: &str = "ccccccc3333333333333333333333333333333cc";

    /// Stands in for GitHub: accepts or refuses a merge request and records
    /// what it was asked, so a test can say exactly which merges were made.
    #[derive(Default)]
    struct FakeGitHub {
        /// The head each accepted or refused merge request was pinned to.
        merges: Mutex<Vec<String>>,
        disarms: Mutex<usize>,
        refuse_with: Mutex<Option<String>>,
        /// How many requests fail to get an answer before GitHub answers.
        unanswered: Mutex<u32>,
        /// Runs while GitHub is being called, before it answers.
        during_merge: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl FakeGitHub {
        fn merges(&self) -> Vec<String> {
            self.merges.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl DirectMergeExecutor for FakeGitHub {
        async fn execute(&self, _: &str) -> anyhow::Result<DirectMergeSuccess> {
            anyhow::bail!("a re-request must be pinned to the head that was checked")
        }

        async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> anyhow::Result<DirectMergeSuccess> {
            let head = head
                .expect("a re-request must be pinned to the head that was checked")
                .to_owned();
            self.merges.lock().unwrap().push(head.clone());
            if let Some(during) = self.during_merge.lock().unwrap().take() {
                during();
            }
            {
                let mut unanswered = self.unanswered.lock().unwrap();
                if *unanswered > 0 {
                    *unanswered -= 1;
                    return Err(anyhow::Error::new(MergeNotAnswered::new(
                        "Post \"https://api.github.com/graphql\": dial tcp: lookup api.github.com: no such host",
                    )));
                }
            }
            match self.refuse_with.lock().unwrap().clone() {
                Some(message) => Err(anyhow::anyhow!(message)),
                None => Ok(DirectMergeSuccess { head_sha: head }),
            }
        }

        async fn disarm(&self, _: &str) -> anyhow::Result<()> {
            *self.disarms.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn intent(approved: Option<&str>) -> MergeIntent {
        MergeIntent::builder()
            .id("mi_1")
            .work_item_id("task_1")
            .pr_url(PR)
            .status(MERGE_INTENT_ACTIVE)
            .maybe_approved_head_sha(approved)
            .requested_at("100")
            .build()
    }

    fn fixes(ci_fixes: usize, conflict_resolutions: usize) -> MergeIntentRemediation {
        MergeIntentRemediation {
            fix_owed: false,
            fix_owed_age_secs: None,
            ci_fixes,
            conflict_resolutions,
        }
    }

    /// A GitHub-native product whose current head the review did or did not
    /// clear.
    fn direct(remediation: MergeIntentRemediation, review: MergeIntentReviewClearance) -> Facts {
        Facts {
            remediation,
            review,
            head_accounted_for: true,
            can_remerge: true,
        }
    }

    /// A product the engine cannot re-request a merge for, with the review
    /// as favourable as it can be.
    fn trunk(remediation: MergeIntentRemediation) -> Facts {
        Facts {
            remediation,
            review: MergeIntentReviewClearance::ReviewedClean,
            head_accounted_for: true,
            can_remerge: false,
        }
    }

    fn returned(outcome: Outcome) -> MergeIntentEnd {
        match outcome {
            Outcome::Return(end) => end,
            other => panic!("expected the request to end, got {other:?}"),
        }
    }

    fn remerged(outcome: Outcome) -> (String, RemergeBasis) {
        match outcome {
            Outcome::Remerge { head, basis } => (head, basis),
            other => panic!("expected the merge to be requested again, got {other:?}"),
        }
    }

    #[test]
    fn an_owed_fix_is_waited_for_whatever_the_heads_say() {
        let owed = MergeIntentRemediation {
            fix_owed: true,
            ..Default::default()
        };
        for facts in [direct(owed, ReviewedClean), trunk(owed)] {
            assert_eq!(decide(&intent(Some(APPROVED)), Some(APPROVED), facts), Outcome::Wait);
            assert_eq!(decide(&intent(Some(APPROVED)), Some(FIXED), facts), Outcome::Wait);
        }
        let still_fresh = MergeIntentRemediation {
            fix_owed: true,
            fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS - 1),
            ..Default::default()
        };
        assert_eq!(
            decide(
                &intent(Some(APPROVED)),
                Some(APPROVED),
                direct(still_fresh, ReviewedClean)
            ),
            Outcome::Wait
        );
    }

    #[test]
    fn an_owed_fix_that_is_never_started_returns_to_review() {
        let stale = MergeIntentRemediation {
            fix_owed: true,
            fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS),
            ..Default::default()
        };
        let end = returned(decide(
            &intent(Some(APPROVED)),
            Some(APPROVED),
            direct(stale, ReviewedClean),
        ));
        assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(end.reason, MERGE_INTENT_REASON_NO_DECISION);
        assert!(end.detail.unwrap().contains("no CI fix was started"));
        let earlier_attempt = MergeIntentRemediation {
            fix_owed: true,
            fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS),
            ci_fixes: 1,
            conflict_resolutions: 0,
        };
        let end = returned(decide(
            &intent(Some(APPROVED)),
            Some(APPROVED),
            direct(earlier_attempt, ReviewedClean),
        ));
        assert_eq!(
            end.status, MERGE_INTENT_NEEDS_REVIEW,
            "an earlier attempt does not satisfy the obligation"
        );
    }

    #[test]
    fn a_pr_as_approved_is_merged_again_without_asking() {
        // Whatever fixes were tried, the PR is the one the person approved.
        for remediation in [fixes(0, 0), fixes(1, 0), fixes(1, 1)] {
            for review in [ReviewedClean, NothingToReview, NotCleared] {
                let (head, basis) = remerged(decide(
                    &intent(Some(APPROVED)),
                    Some(APPROVED),
                    direct(remediation, review),
                ));
                assert_eq!(head, APPROVED);
                assert_eq!(basis, RemergeBasis::Unchanged);
            }
        }
    }

    #[test]
    fn a_pr_changed_only_by_automatic_fixes_the_review_cleared_is_merged_again() {
        for (review, basis) in [
            (ReviewedClean, RemergeBasis::FixReviewedClean),
            (NothingToReview, RemergeBasis::FixBelowReviewThreshold),
        ] {
            for remediation in [fixes(1, 0), fixes(0, 2), fixes(1, 1)] {
                let outcome = decide(&intent(Some(APPROVED)), Some(FIXED), direct(remediation, review));
                assert_eq!(
                    remerged(outcome),
                    (FIXED.to_owned(), basis),
                    "pinned to the checked head"
                );
            }
        }
    }

    #[test]
    fn fixes_the_review_did_not_clear_need_review_and_say_which_fix() {
        for (remediation, what) in [
            (fixes(1, 0), "an automatic CI fix changed the PR"),
            (fixes(0, 2), "an automatic conflict fix changed the PR"),
            (fixes(1, 1), "automatic CI and conflict fixes changed the PR"),
        ] {
            let end = returned(decide(
                &intent(Some(APPROVED)),
                Some(FIXED),
                direct(remediation, NotCleared),
            ));
            assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
            assert_eq!(end.reason, MERGE_INTENT_REASON_NO_DECISION);
            assert_eq!(end.decided_head_sha.as_deref(), Some(FIXED));
            let detail = end.detail.unwrap();
            assert!(detail.contains(what), "{detail}");
            assert!(detail.starts_with("Review before merging again: "), "{detail}");
            assert!(detail.contains("(aaaaaaa → bbbbbbb)"), "{detail}");
            assert!(
                detail.ends_with("the automatic review has not cleared the result."),
                "{detail}"
            );
            assert!(!detail.contains(APPROVED), "heads are abbreviated: {detail}");
        }
    }

    #[test]
    fn a_pr_changed_with_no_fix_to_account_for_it_needs_review() {
        // A clean review does not make someone else's push the engine's fix.
        for facts in [direct(fixes(0, 0), ReviewedClean), trunk(fixes(0, 0))] {
            let end = returned(decide(&intent(Some(APPROVED)), Some(FIXED), facts));
            assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
            assert_eq!(end.reason, MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION);
        }
    }

    #[test]
    fn a_request_is_merged_again_only_so_many_times() {
        let mut spent = intent(Some(APPROVED));
        spent.automatic_merges = MAX_AUTOMATIC_MERGES;
        for (head, facts) in [
            (APPROVED, direct(fixes(1, 0), NotCleared)),
            (FIXED, direct(fixes(1, 0), ReviewedClean)),
        ] {
            let end = returned(decide(&spent, Some(head), facts));
            assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
            assert_eq!(end.reason, MERGE_INTENT_REASON_REMERGE_LIMIT);
            assert!(end.detail.unwrap().contains("3 times"));
        }
        let mut one_left = intent(Some(APPROVED));
        one_left.automatic_merges = MAX_AUTOMATIC_MERGES - 1;
        remerged(decide(&one_left, Some(FIXED), direct(fixes(1, 0), ReviewedClean)));
    }

    #[test]
    fn a_product_the_engine_cannot_merge_for_returns_to_review_as_before() {
        for remediation in [fixes(0, 0), fixes(1, 0)] {
            let end = returned(decide(&intent(Some(APPROVED)), Some(APPROVED), trunk(remediation)));
            assert_eq!(end.status, MERGE_INTENT_LAPSED);
            assert_eq!(end.reason, MERGE_INTENT_REASON_ATTEMPT_ENDED);
        }
        let end = returned(decide(&intent(Some(APPROVED)), Some(FIXED), trunk(fixes(1, 1))));
        assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(end.reason, MERGE_INTENT_REASON_NO_DECISION);
        assert_eq!(
            end.detail.as_deref(),
            Some("Review before merging again: automatic CI and conflict fixes changed the PR (aaaaaaa → bbbbbbb).")
        );
    }

    #[test]
    fn a_head_that_cannot_be_compared_is_never_treated_as_unchanged() {
        for (approved, current) in [(None, Some(FIXED)), (Some(APPROVED), None), (None, None)] {
            let end = returned(decide(&intent(approved), current, direct(fixes(1, 0), ReviewedClean)));
            assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
            assert_eq!(end.reason, MERGE_INTENT_REASON_NO_DECISION);
        }
    }

    struct Fixture {
        db: WorkDb,
        candidate: PendingMergeCheck,
        github: FakeGitHub,
    }

    /// A chore in review on [`PR`], probed green and mergeable at `head`.
    fn fixture(head: &str) -> Fixture {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let product = boss_work_db::test_support::create_test_product_named(&db, "Merge intent");
        let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Ship it");
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let fixture = Fixture {
            db,
            candidate: PendingMergeCheck {
                work_item_id: task.id,
                product_id: product.id,
                pr_url: PR.into(),
            },
            github: FakeGitHub::default(),
        };
        fixture.probe(head, "success");
        fixture
    }

    impl Fixture {
        fn probe(&self, head: &str, ci: &'static str) {
            self.observe(head, ci);
            // Ready requires a current-head AI state that is not still due.
            // A green probe with a review due lands in AI Review, and settle is
            // a no-op. A no-op skip records a skip verdict instead.
            if ci == "success" {
                self.mark_head_reviewed_clean(head);
            }
        }

        fn observe(&self, head: &str, ci: &'static str) {
            self.db
                .update_task_pr_poll_state(
                    &self.candidate.work_item_id,
                    PrPollStateInput {
                        caller: "merge_intent_test",
                        ci_required_state: ci,
                        review_required_state: "approved",
                        pr_mergeable_state: "mergeable",
                        pr_head_sha: Some(head),
                        ..Default::default()
                    },
                )
                .unwrap();
        }

        fn mark_head_reviewed_clean(&self, head_sha: &str) {
            let execution = self
                .db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&self.candidate.work_item_id)
                        .kind(ExecutionKind::PrReview)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            let conn = self.db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
            WorkDb::insert_review_verdict_in_tx(
                &conn,
                &execution.id,
                &self.candidate.work_item_id,
                &ReviewVerdictInput {
                    head_sha: Some(head_sha.to_owned()),
                    findings_count: 0,
                    revision_warranted: false,
                    gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
                },
            )
            .unwrap();
        }

        async fn settle(&self) {
            settle_after_clean_probe(&self.db, &NoopExecutionPublisher, &self.candidate, &self.github).await;
        }

        /// A merge request for `head` that GitHub accepted a moment ago, so
        /// fixes started afterwards count as made for it.
        fn request_accepted(&self, head: &str) -> MergeIntent {
            let id = &self.candidate.work_item_id;
            self.db
                .record_github_merge_intent(
                    GithubMergeIntentInsertInput::builder()
                        .work_item_id(id)
                        .pr_url(PR)
                        .head_sha(head)
                        .build(),
                    "{}",
                )
                .unwrap();
            let intent = self.db.record_merge_intent(id, PR, Some(head)).unwrap();
            self.db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                    [],
                )
                .unwrap();
            intent
        }

        /// The submission left GitHub's queue without merging, as the poller
        /// records it once the timeline and the next probe say so.
        fn attempt_ended(&self) {
            let id = &self.candidate.work_item_id;
            self.db.retire_github_merge_intent(id, PR, "dequeued").unwrap();
            self.db.set_task_merge_queue_state(id, None, None).unwrap();
        }

        fn task(&self) -> Task {
            match self.db.get_work_item(&self.candidate.work_item_id).unwrap() {
                WorkItem::Task(task) | WorkItem::Chore(task) => task,
                other => panic!("expected a chore, got {other:?}"),
            }
        }

        /// A revision of the item, created the way its `created_via` source
        /// creates one.
        fn revision(&self, created_via: &str) -> Task {
            self.db
                .create_revision(
                    CreateRevisionInput::builder()
                        .parent_task_id(&self.candidate.work_item_id)
                        .description(format!("Follow-up from {created_via}"))
                        .created_via(created_via)
                        .build(),
                    &FakePrStateChecker::always(PrOpenState::Open),
                )
                .unwrap()
        }

        /// The revision's worker pushed and stopped.
        fn deliver(&self, revision: &Task) {
            self.db
                .connect()
                .unwrap()
                .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
                .unwrap();
        }

        /// A live execution for the revision, as dispatch leaves it before Stop.
        fn start_running(&self, revision: &Task) -> WorkExecution {
            self.db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&revision.id)
                        .kind(ExecutionKind::RevisionImplementation)
                        .status(ExecutionStatus::Running)
                        .build(),
                )
                .unwrap()
        }

        /// The revision's worker pushed `head` and stopped: the push is
        /// recorded on the revision's execution the way a worker's pull
        /// request completion records it, including filling an attempt that
        /// already went terminal with no produced head.
        fn deliver_pushing(&self, revision: &Task, head: &str) {
            let execution = self.start_running(revision);
            self.finish_pushing(&execution, revision, head);
        }

        fn finish_pushing(&self, execution: &WorkExecution, revision: &Task, head: &str) {
            self.db
                .record_worker_pr_completion(
                    &execution.id,
                    PR,
                    Some(head),
                    None,
                    WorkerPrCompletionTarget::InReview,
                    None,
                )
                .unwrap();
            self.deliver(revision);
        }

        /// The review gate declined to review `head` for `gate_outcome`.
        fn skip_review(&self, head: &str, gate_outcome: &'static str) {
            let producer = self
                .db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&self.candidate.work_item_id)
                        .kind(ExecutionKind::ChoreImplementation)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            self.db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                    [&producer.id],
                )
                .unwrap();
            self.db
                .record_skip_review_verdict(&producer.id, &self.candidate.work_item_id, Some(head), gate_outcome)
                .unwrap();
        }

        /// The submission GitHub holds for the item, if the engine has one.
        fn submitted_head(&self) -> Option<String> {
            self.db
                .get_active_github_merge_intent(&self.candidate.work_item_id, PR)
                .unwrap()
                .map(|intent| intent.head_sha)
        }

        fn standing(&self) -> Option<MergeIntent> {
            self.db.active_merge_intent(&self.candidate.work_item_id, PR).unwrap()
        }

        fn on_card(&self) -> Option<MergeIntent> {
            self.task().merge_intent
        }
    }

    #[tokio::test]
    async fn a_deferred_conflict_ready_card_does_not_settle() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        f.db.update_task_pr_poll_state(
            id,
            PrPollStateInput {
                caller: "merge_intent_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some(APPROVED),
                ..Default::default()
            },
        )
        .unwrap();
        f.db.record_conflict_deferral(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap();
        match f.db.get_work_item(id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => {
                assert_eq!(task.review_section, Some(ReviewSection::Ready));
                assert!(task.conflict_resolution_deferred);
                assert!(!task.ready_for_review);
                let blocking = task
                    .merge_blocking_state
                    .as_ref()
                    .expect("deferred conflict still shows a conflict badge");
                assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
            }
            other => panic!("expected a chore, got {other:?}"),
        }
        f.settle().await;
        assert!(
            f.standing().is_some(),
            "a deferred conflict in Ready is not mergeable, so the request stays standing"
        );
    }

    #[tokio::test]
    async fn a_deferred_conflict_without_a_merge_request_labels_the_card_and_stays_ready() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.update_task_pr_poll_state(
            id,
            PrPollStateInput {
                caller: "merge_intent_test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "conflicting",
                pr_head_sha: Some(APPROVED),
                ..Default::default()
            },
        )
        .unwrap();
        f.db.record_conflict_deferral(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap();
        match f.db.get_work_item(id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => {
                assert_eq!(task.review_section, Some(ReviewSection::Ready));
                assert!(task.conflict_resolution_deferred);
                assert!(!task.ready_for_review);
                let blocking = task
                    .merge_blocking_state
                    .as_ref()
                    .expect("deferred conflict without a merge request still has a badge");
                assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
                assert!(
                    blocking.status_line.contains("resolution waits for a merge request"),
                    "{}",
                    blocking.status_line
                );
            }
            other => panic!("expected a chore, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_needs_review_card_stays_ready_with_an_informational_label() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        let intent = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        f.db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_NO_DECISION,
                detail: Some("Review the change, then merge again.".to_owned()),
                decided_head_sha: Some(APPROVED.to_owned()),
            },
        )
        .unwrap();
        match f.db.get_work_item(id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => {
                assert_eq!(task.review_section, Some(ReviewSection::Ready));
                assert!(task.ready_for_review);
                let blocking = task
                    .merge_blocking_state
                    .as_ref()
                    .expect("needs_review still labels the card");
                assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
            }
            other => panic!("expected a chore, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_late_request_on_a_parked_row_is_not_settled_by_a_clean_probe() {
        let f = fixture(APPROVED);
        f.db.park_work_item_as_actor(&f.candidate.work_item_id, true, Some("pause merge"), "human")
            .unwrap();
        // Parking ends existing requests; model a request recorded by a
        // concurrent writer after the park, before the poller's confirmation.
        f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(APPROVED))
            .unwrap();
        assert!(f.standing().is_some());
        f.settle().await;
        assert!(f.standing().is_some());
        assert!(f.github.merges().is_empty(), "a parked item is never merged");
        f.db.park_work_item_as_actor(&f.candidate.work_item_id, false, None, "human")
            .unwrap();
        f.probe(APPROVED, "success");
        f.settle().await;
        assert_eq!(f.github.merges(), [APPROVED], "the request stands once it is un-parked");
        assert_eq!(f.standing().unwrap().automatic_merges, 1);
    }

    #[tokio::test]
    async fn readiness_alone_never_creates_or_ends_a_request() {
        let f = fixture(APPROVED);
        f.settle().await;
        assert!(f.on_card().is_none());
        assert!(
            f.github.merges().is_empty(),
            "a ready card with no request is not merged"
        );
    }

    #[tokio::test]
    async fn a_live_submission_keeps_the_request_standing() {
        let f = fixture(APPROVED);
        f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(APPROVED))
            .unwrap();
        // GitHub accepted the request: the card is in Merging, not Ready.
        f.db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&f.candidate.work_item_id)
                .pr_url(PR)
                .head_sha(APPROVED)
                .build(),
            "{}",
        )
        .unwrap();
        f.settle().await;
        assert!(f.standing().is_some());
        // A lane demotion alone (armed auto-merge under red CI clears the
        // lane but not the submission) is still a live submission.
        f.db.set_task_merge_queue_state(&f.candidate.work_item_id, None, None)
            .unwrap();
        f.settle().await;
        assert!(f.standing().is_some());
        assert!(f.github.merges().is_empty(), "the live submission owns the merge");
    }

    #[tokio::test]
    async fn a_request_waits_through_the_fix_and_is_merged_again_once_it_lands() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        let requested = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        // The merge queue rejected the PR on failed checks.
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap();
        f.settle().await;
        assert!(f.standing().is_some(), "the CI fix that is owed has not started");
        // CI remediation starts as `ci_watch` starts it: the attempt is
        // minted, the card is blocked, then unblocked for its revision.
        let attempt =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(format!("mq:{APPROVED}"))
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("merge_queue_rebounce")
                    .before_commit_sha("queue-commit")
                    .build(),
            )
            .unwrap()
            .unwrap();
        f.db.mark_chore_blocked_ci_failure(id, PR, Some(&attempt.id)).unwrap();
        f.settle().await;
        assert!(f.standing().is_some(), "blocked on the CI failure being fixed");
        let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
        f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        f.db.clear_chore_blocked_ci_failure(id, PR).unwrap();
        f.settle().await;
        assert!(f.standing().is_some(), "the fix attempt is still running");
        // The fix lands on a new head, which retires the queue-side attempt
        // the way the poller's reaper does (abandoned as superseded, never
        // succeeded), but required CI has not finished on the new head yet.
        f.deliver_pushing(&revision, FIXED);
        f.db.mark_ci_remediation_abandoned(&attempt.id, "merge_queue_trigger_superseded")
            .unwrap();
        assert_eq!(
            f.db.get_ci_remediation(&attempt.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(FIXED),
            "the reaper's retirement keeps the head the fix pushed"
        );
        f.probe(FIXED, "in_progress");
        f.settle().await;
        assert!(f.standing().is_some(), "CI is still running on the fixed head");
        assert!(f.github.merges().is_empty(), "nothing is merged until the fix is green");
        // Green, and the automatic review of the fixed head found nothing.
        f.probe(FIXED, "success");
        f.settle().await;
        assert_eq!(f.github.merges(), [FIXED], "requested again, pinned to the fixed head");
        let shown = f.on_card().unwrap();
        assert_eq!(shown.id, requested.id, "the same request, on its next attempt");
        assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
        assert_eq!(shown.approved_head_sha.as_deref(), Some(APPROVED));
        assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
        assert_eq!(shown.automatic_merges, 1);
        assert_eq!(f.submitted_head().as_deref(), Some(FIXED));
        assert_eq!(f.task().merge_queue_state.as_deref(), Some("queued"), "back in Merging");
        // Settling again changes nothing: the new submission is live.
        f.settle().await;
        assert_eq!(f.github.merges().len(), 1);
    }

    #[tokio::test]
    async fn a_request_removed_from_the_queue_by_hand_is_not_settled_again() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        f.db.note_merge_intent_left_queue(
            id,
            PR,
            "manual_removal",
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
        f.settle().await;
        let shown = f.on_card().unwrap();
        assert_eq!(shown.status, MERGE_INTENT_LAPSED);
        assert_eq!(
            shown.reason.as_deref(),
            Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE)
        );
        assert!(
            f.github.merges().is_empty(),
            "a request someone took back is not merged"
        );
    }

    #[tokio::test]
    async fn queue_eviction_does_not_settle_while_ai_review_is_due() {
        for (label, expected_state) in [
            ("not_reviewed", AI_REVIEW_STATE_NOT_REVIEWED),
            ("review_queued", AI_REVIEW_STATE_REVIEW_QUEUED),
            ("reviewing", AI_REVIEW_STATE_REVIEWING),
            ("reviewed_with_findings", AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS),
        ] {
            let f = fixture(APPROVED);
            let id = &f.candidate.work_item_id;
            match label {
                "not_reviewed" => {
                    // An unknown PR head is still due for review (`not_reviewed`).
                    // Observing a new SHA on an in-review card with no batch is
                    // `review_not_required`, which Ready would still accept.
                    f.db.connect()
                        .unwrap()
                        .execute("UPDATE tasks SET pr_head_sha = NULL WHERE id = ?1", [id])
                        .unwrap();
                }
                "review_queued" => {
                    f.db.create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(id)
                            .kind(ExecutionKind::PrReview)
                            .status(ExecutionStatus::Ready)
                            .build(),
                    )
                    .unwrap();
                }
                "reviewing" => {
                    let execution =
                        f.db.create_execution(
                            CreateExecutionInput::builder()
                                .work_item_id(id)
                                .kind(ExecutionKind::PrReview)
                                .status(ExecutionStatus::Ready)
                                .build(),
                        )
                        .unwrap();
                    f.db.connect()
                        .unwrap()
                        .execute(
                            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                            [&execution.id],
                        )
                        .unwrap();
                }
                "reviewed_with_findings" => {
                    let execution =
                        f.db.create_execution(
                            CreateExecutionInput::builder()
                                .work_item_id(id)
                                .kind(ExecutionKind::PrReview)
                                .status(ExecutionStatus::Ready)
                                .build(),
                        )
                        .unwrap();
                    f.db.connect()
                        .unwrap()
                        .execute(
                            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                            [&execution.id],
                        )
                        .unwrap();
                    let conn = f.db.connect().unwrap();
                    WorkDb::insert_review_verdict_in_tx(
                        &conn,
                        &execution.id,
                        id,
                        &ReviewVerdictInput {
                            head_sha: Some(APPROVED.to_owned()),
                            findings_count: 1,
                            revision_warranted: true,
                            gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
                        },
                    )
                    .unwrap();
                }
                other => panic!("unknown setup {other}"),
            }
            f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
            f.db.connect()
                .unwrap()
                .execute(
                    "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                    [],
                )
                .unwrap();
            f.db.note_merge_intent_left_queue(
                id,
                PR,
                "merge_conflict",
                boss_engine_utils::epoch_time::now_epoch_secs(),
            )
            .unwrap();
            match f.db.get_work_item(id).unwrap() {
                WorkItem::Task(task) | WorkItem::Chore(task) => {
                    assert_eq!(task.ai_review_state.as_deref(), Some(expected_state), "{label}");
                    assert_eq!(task.review_section, Some(ReviewSection::Blocked), "{label}");
                }
                other => panic!("expected a chore, got {other:?}"),
            }
            f.settle().await;
            assert!(
                f.standing().is_some(),
                "{label}: queue rejection must not settle while AI review is still due"
            );
        }
    }

    #[tokio::test]
    async fn a_stale_owed_fix_with_no_attempt_ends_in_review() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap();
        assert!(f.standing().is_some());
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents
                 SET fix_owed_since = CAST(CAST(strftime('%s','now') AS INTEGER) - 700 AS TEXT)
                 WHERE work_item_id = ?1 AND status = 'active'",
                [id],
            )
            .unwrap();
        f.settle().await;
        assert!(f.standing().is_none());
        let shown = f.on_card().unwrap();
        assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_NO_DECISION));
        assert!(shown.detail.unwrap().contains("no CI fix was started"));
    }

    #[tokio::test]
    async fn a_declined_ci_fix_ends_rather_than_waiting() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.set_ci_attempt_budget(id, Some(0)).unwrap();
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap();
        f.db.decline_owed_merge_intent_ci_fix(id, PR, crate::work::MergeIntentCiFixDecline::BudgetExhausted)
            .unwrap();
        f.settle().await;
        assert!(f.standing().is_none(), "nothing will mint a CI fix");
        assert_eq!(f.on_card().unwrap().status, MERGE_INTENT_NEEDS_REVIEW);
    }

    #[tokio::test]
    async fn a_stale_owed_fix_ends_even_after_an_earlier_ci_attempt_finished() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        // A PR-branch CI fix that ran and finished after the request, before the
        // failed-checks dequeue that owes a second one.
        let earlier =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger("earlier-head")
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("pr_branch_ci")
                    .build(),
            )
            .unwrap()
            .unwrap();
        f.db.mark_ci_remediation_abandoned(&earlier.id, "done").unwrap();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
            .unwrap();
        // Order: request < earlier attempt < fix owed since < now - 600.
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE merge_intents
             SET created_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 2000 AS TEXT)
             WHERE work_item_id = ?1 AND status = 'active'",
            [id],
        )
        .unwrap();
        conn.execute(
            "UPDATE ci_remediations SET created_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 1500 AS TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE merge_intents
             SET fix_owed_since = CAST(CAST(strftime('%s','now') AS INTEGER) - 700 AS TEXT)
             WHERE work_item_id = ?1 AND status = 'active'",
            [id],
        )
        .unwrap();
        drop(conn);
        let standing = f.standing().unwrap();
        let remediation = f.db.merge_intent_remediation(&standing).unwrap();
        assert_eq!(remediation.ci_fixes, 1, "the earlier attempt postdates the request");
        assert!(remediation.fix_owed, "no attempt was minted for the dequeue");
        f.settle().await;
        assert!(f.standing().is_none());
        assert_eq!(f.on_card().unwrap().status, MERGE_INTENT_NEEDS_REVIEW);
    }

    #[tokio::test]
    async fn a_standing_request_is_merged_again_after_a_pure_rebase_conflict_fix() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        let requested = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        let attempt =
            f.db.insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base")
                    .head_sha_before(APPROVED)
                    .build(),
            )
            .unwrap()
            .unwrap();
        f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
            .unwrap();
        f.observe(FIXED, "success");
        // The review gate skipped the push: nothing changed but the base.
        f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
        f.settle().await;
        assert_eq!(f.github.merges(), [FIXED]);
        let shown = f.on_card().unwrap();
        assert_eq!(shown.id, requested.id);
        assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
        assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
        assert_eq!(shown.automatic_merges, 1);
    }

    /// The whole of what went wrong on mono#3949 up to the point the review
    /// asked for changes: Merge is clicked on a PR with a deferred conflict,
    /// a worker resolves the conflict, CI fails on the result and a worker
    /// fixes it. GitHub auto-merge is turned off while the workers push, and
    /// the merge is requested again once the fixed head is green, mergeable
    /// and cleared by the automatic review. Every step is in the log.
    #[tokio::test]
    async fn a_merge_request_survives_a_conflict_revision_and_a_ci_fix_and_is_merged_again() {
        let log = TraceLog::default();
        let _guard = log.install();
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        let requested = f.request_accepted(APPROVED);

        // The conflict is released to the resolver, which hands it to a worker.
        f.db.mark_chore_blocked_merge_conflict(id, PR).unwrap();
        let conflict =
            f.db.insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base")
                    .head_sha_before(APPROVED)
                    .build(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(f.task().merge_queue_state.as_deref(), Some("resolving_conflicts"));
        let conflict_revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", conflict.id));
        f.db.set_conflict_resolution_revision_task_id(&conflict.id, &conflict_revision.id)
            .unwrap();
        assert!(
            log.has(&[
                "merge intent: request kept; its merge attempt was stopped",
                "Conflict resolution needs a revision",
                "github_auto_merge_disarm_queued=true",
            ]),
            "the stop that turns auto-merge off says why, and that the request is kept"
        );
        assert!(log.has(&[
            "merge intent: request kept; an automatic fix revision started for it",
            CREATED_VIA_MERGE_CONFLICT_PREFIX,
        ]));

        // The poller turns GitHub auto-merge off: a worker is about to push
        // a conflict resolution nobody has reviewed.
        assert!(f.db.merge_disarm_pending(id, PR).unwrap());
        crate::merge_when_ready::disarm_stopped_merge(&f.db, &NoopExecutionPublisher, &f.candidate, &f.github).await;
        assert_eq!(*f.github.disarms.lock().unwrap(), 1);
        assert!(!f.db.merge_disarm_pending(id, PR).unwrap());
        assert!(
            log.has(&[
                "GitHub auto-merge turned off for a stopped merge attempt",
                "Conflict resolution needs a revision",
                "merge_request_standing=true",
            ]),
            "the disarm names its cause"
        );
        assert_eq!(
            f.standing().unwrap().id,
            requested.id,
            "the request outlives the attempt"
        );

        // The worker resolves the conflict; CI fails on the result.
        // It retires the way the poller retires it on a clean probe, which
        // records no head of its own: the head comes from what the worker's
        // revision pushed.
        f.deliver_pushing(&conflict_revision, RESOLVED);
        f.observe(RESOLVED, "fail");
        f.db.clear_resolved_pr_signal(id, PR, false).unwrap();
        assert_eq!(
            f.db.get_conflict_resolution(&conflict.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(RESOLVED),
            "retiring the conflict records the head its fix pushed"
        );
        f.settle().await;
        let ci_fix =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(RESOLVED)
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("pr_branch_ci")
                    .build(),
            )
            .unwrap()
            .unwrap();
        f.db.mark_chore_blocked_ci_failure(id, PR, Some(&ci_fix.id)).unwrap();
        let ci_revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", ci_fix.id));
        f.db.set_ci_remediation_revision_task_id(&ci_fix.id, &ci_revision.id)
            .unwrap();
        f.db.clear_chore_blocked_ci_failure(id, PR).unwrap();
        f.settle().await;
        assert!(f.github.merges().is_empty(), "nothing is merged while a fix is running");
        assert_eq!(f.standing().unwrap().id, requested.id);

        // The CI fix lands: green, mergeable, and reviewed clean.
        f.deliver_pushing(&ci_revision, FIXED);
        f.probe(FIXED, "success");
        f.db.clear_resolved_pr_signal(id, PR, true).unwrap();
        assert_eq!(
            f.db.get_ci_remediation(&ci_fix.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(FIXED),
            "retiring the CI fix records the head its fix pushed"
        );
        f.settle().await;

        assert_eq!(
            f.github.merges(),
            [FIXED],
            "one merge, pinned to the head that was checked"
        );
        assert_eq!(f.submitted_head().as_deref(), Some(FIXED));
        assert_eq!(f.task().merge_queue_state.as_deref(), Some("queued"), "back in Merging");
        let standing = f.standing().unwrap();
        assert_eq!(standing.id, requested.id);
        assert_eq!(standing.approved_head_sha.as_deref(), Some(APPROVED));
        assert_eq!(standing.decided_head_sha.as_deref(), Some(FIXED));
        assert_eq!(standing.automatic_merges, 1);
        assert!(
            log.has(&[
                "merge intent: item is mergeable again; request kept and merge requested again",
                "fix_reviewed_clean",
                FIXED,
            ]),
            "the re-request is logged with its reason"
        );
        f.settle().await;
        assert_eq!(f.github.merges().len(), 1, "the new submission owns the merge");
    }

    /// Retirement can run as soon as the push is visible, before Stop marks
    /// the revision's execution completed. Completing afterwards still fills
    /// the hop, and the standing request is merged again.
    #[tokio::test]
    async fn a_conflict_retired_before_the_revision_finishes_still_remerges() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let conflict =
            f.db.insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .head_sha_before(APPROVED)
                    .build(),
            )
            .unwrap()
            .unwrap();
        let revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", conflict.id));
        f.db.set_conflict_resolution_revision_task_id(&conflict.id, &revision.id)
            .unwrap();
        let execution = f.start_running(&revision);
        f.db.clear_resolved_pr_signal(id, PR, false).unwrap();
        assert_eq!(
            f.db.get_conflict_resolution(&conflict.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            None,
            "retirement before Stop has no produced head yet"
        );
        f.finish_pushing(&execution, &revision, FIXED);
        assert_eq!(
            f.db.get_conflict_resolution(&conflict.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(FIXED),
            "completion fills the hop from this execution's delivery"
        );
        f.probe(FIXED, "success");
        f.settle().await;
        assert_eq!(f.github.merges(), [FIXED]);
    }

    /// The merge-queue reaper can abandon the attempt on the pushed head while
    /// the revision is still running. Completing afterwards still fills the hop.
    #[tokio::test]
    async fn a_reaper_abandon_before_the_revision_finishes_still_remerges() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let attempt =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(format!("mq:{APPROVED}"))
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("merge_queue_rebounce")
                    .before_commit_sha("queue-commit")
                    .build(),
            )
            .unwrap()
            .unwrap();
        let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
        f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        let execution = f.start_running(&revision);
        f.db.mark_ci_remediation_abandoned(&attempt.id, "merge_queue_trigger_superseded")
            .unwrap();
        assert_eq!(
            f.db.get_ci_remediation(&attempt.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            None,
            "the reaper ran before the revision recorded a head"
        );
        f.finish_pushing(&execution, &revision, FIXED);
        assert_eq!(
            f.db.get_ci_remediation(&attempt.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(FIXED)
        );
        f.probe(FIXED, "success");
        f.settle().await;
        assert_eq!(f.github.merges(), [FIXED]);
    }

    /// An outside push between this execution's delivery and a later teardown
    /// snapshot is not absorbed into the hop. Settling at that later head
    /// does not re-merge automatically.
    #[tokio::test]
    async fn an_outside_push_after_the_fix_is_not_absorbed_into_it() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let conflict =
            f.db.insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .head_sha_before(APPROVED)
                    .build(),
            )
            .unwrap()
            .unwrap();
        let revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", conflict.id));
        f.db.set_conflict_resolution_revision_task_id(&conflict.id, &revision.id)
            .unwrap();
        let execution = f.start_running(&revision);
        f.finish_pushing(&execution, &revision, FIXED);
        f.db.clear_resolved_pr_signal(id, PR, false).unwrap();
        assert_eq!(
            f.db.get_conflict_resolution(&conflict.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(FIXED),
            "the attempt keeps the head this execution pushed"
        );
        f.probe(OUTSIDE, "success");
        f.settle().await;
        assert!(f.github.merges().is_empty(), "an outside push is not merged as a fix");
        let shown = f.on_card().unwrap();
        assert_eq!(
            shown.reason.as_deref(),
            Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
        );
    }

    /// A verified rebounce delivery is a hop in the chain. A later conflict
    /// fix on that head still re-merges.
    #[tokio::test]
    async fn a_verified_requeue_hop_then_another_fix_still_remerges() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.request_accepted(APPROVED);
        f.attempt_ended();
        const QUEUE: &str = "cccccccccccccccccccccccccccccccccccccccc";
        let attempt =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(format!("mq:{APPROVED}"))
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks(r#"[{"name":"bazel-build-test","target_url":"https://buildkite.com/example/1"}]"#)
                    .failure_kind("merge_queue_rebounce")
                    .before_commit_sha(QUEUE)
                    .build(),
            )
            .unwrap()
            .unwrap();
        let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
        f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        let execution = f.start_running(&revision);
        let now = chrono::DateTime::from_timestamp(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
            0,
        )
        .unwrap()
        .to_rfc3339();
        let payload = RunDoneProposalPayload {
            outcome: RunDoneOutcome::Delivered,
            summary: "Verified and requeued".into(),
            question: None,
            queue_ci_evidence: Some(
                QueueCiEvidence::builder()
                    .main_sha("dddddddddddddddddddddddddddddddddddddddd")
                    .verified_head_sha(FIXED)
                    .queue_sha(QUEUE)
                    .queue_base_sha("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
                    .runs(vec![QueueCiRun {
                        check_name: "bazel-build-test".into(),
                        source_url: "https://buildkite.com/example/1".into(),
                        command: "bazel test //tools/boss/engine/core:engine_lib_test".into(),
                        exit_code: 0,
                        output: "passed".into(),
                        coverage: "whole job".into(),
                    }])
                    .queue_entry_id("MQE_receipt")
                    .queue_entry_enqueued_at(now)
                    .build(),
            ),
            superseded_by: None,
        };
        let applied =
            f.db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &revision.id,
                kind: ProposalKind::RunDone,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "verified-requeue",
            })
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(
            applied.state,
            ProposalState::Applied,
            "{}",
            applied.decision_reason.unwrap_or_default()
        );
        assert_eq!(
            f.db.get_ci_remediation(&attempt.id)
                .unwrap()
                .unwrap()
                .failure_reason
                .as_deref(),
            Some("verified_requeue")
        );
        assert_eq!(
            f.db.get_ci_remediation(&attempt.id)
                .unwrap()
                .unwrap()
                .head_sha_after
                .as_deref(),
            Some(FIXED)
        );
        f.finish_pushing(&execution, &revision, FIXED);
        let conflict =
            f.db.insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .head_sha_before(FIXED)
                    .build(),
            )
            .unwrap()
            .unwrap();
        f.db.mark_conflict_resolution_succeeded(&conflict.id, Some(RESOLVED))
            .unwrap();
        f.probe(RESOLVED, "success");
        f.settle().await;
        assert_eq!(f.github.merges(), [RESOLVED]);
    }

    /// What actually ended the request on mono#3949: the automatic review of
    /// the conflict resolution asked for changes. That ends the request, and
    /// the card must still say so after the CI fix that follows.
    #[tokio::test]
    async fn review_findings_on_a_fix_end_the_request_and_the_card_keeps_saying_why() {
        let log = TraceLog::default();
        let _guard = log.install();
        let f = fixture(APPROVED);
        let requested = f.request_accepted(APPROVED);
        f.attempt_ended();
        let conflict_revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}attempt"));
        f.deliver(&conflict_revision);
        assert!(f.standing().is_some(), "a conflict fix keeps the request");

        let findings = f.revision("pr_review:prp_1");
        let ended = f.on_card().unwrap();
        assert_eq!(ended.id, requested.id);
        assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
        assert_eq!(
            ended.reason.as_deref(),
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
        );
        let sentence = ended.detail.clone().unwrap();
        assert!(
            sentence.contains("the automatic review asked for changes"),
            "{sentence}"
        );
        assert!(sentence.ends_with("then merge again."), "{sentence}");
        f.deliver(&findings);

        // A CI-fix revision and the head move it causes must not take the ended request's sentence off the card.
        let ci_revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt"));
        f.deliver(&ci_revision);
        f.probe(FIXED, "success");
        f.settle().await;

        assert!(f.github.merges().is_empty(), "an ended request is never merged");
        let shown = f.on_card().expect("the card still explains the ended request");
        assert_eq!(shown.id, requested.id);
        assert_eq!(shown.detail.as_deref(), Some(sentence.as_str()));
        assert_eq!(f.task().review_section, Some(ReviewSection::Ready));
        // The merge poller logs endings at the start of each pass.
        assert_eq!(f.db.trace_ended_merge_intents().unwrap(), 1);
        assert!(
            log.has(&[
                "merge intent: request ended",
                "non_remediation_revision",
                "the automatic review asked for changes",
            ]),
            "an ending a trigger made is logged with its reason"
        );
    }

    #[tokio::test]
    async fn fixes_the_review_never_cleared_return_the_card_with_the_reason() {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        let requested = f.request_accepted(APPROVED);
        f.attempt_ended();
        let attempt =
            f.db.insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base")
                    .head_sha_before(APPROVED)
                    .build(),
            )
            .unwrap()
            .unwrap();
        f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
            .unwrap();
        f.observe(FIXED, "success");
        // The review-cycle cap stopped the review: the fixed head was never judged.
        f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP);
        assert_eq!(f.task().review_section, Some(ReviewSection::Ready));
        f.settle().await;

        assert!(f.github.merges().is_empty(), "a missing judgement is not approval");
        let shown = f.on_card().unwrap();
        assert_eq!(shown.id, requested.id);
        assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_NO_DECISION));
        let sentence = shown.detail.unwrap();
        assert!(
            sentence.contains("an automatic conflict fix changed the PR"),
            "{sentence}"
        );
        assert!(sentence.contains("has not cleared the result"), "{sentence}");
    }

    #[tokio::test]
    async fn a_merge_github_refuses_ends_the_request_with_githubs_answer() {
        let log = TraceLog::default();
        let _guard = log.install();
        let f = fixture(APPROVED);
        let requested = f.request_accepted(APPROVED);
        f.attempt_ended();
        *f.github.refuse_with.lock().unwrap() =
            Some("gh pr merge failed: Pull request is not mergeable\nmore output".to_owned());
        f.settle().await;

        assert_eq!(f.github.merges(), [APPROVED]);
        assert!(f.standing().is_none());
        assert!(f.submitted_head().is_none(), "nothing is recorded for a refused merge");
        let shown = f.on_card().unwrap();
        assert_eq!(shown.id, requested.id);
        assert_eq!(shown.status, MERGE_INTENT_LAPSED);
        assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_REMERGE_REFUSED));
        assert_eq!(
            shown.detail.as_deref(),
            Some(
                "Merge again when ready: GitHub refused the automatic merge at aaaaaaa (gh pr merge failed: Pull request is not mergeable)."
            )
        );
        assert!(log.has(&["merge intent: request ended", "remerge_refused"]));
        // The refusal is the answer: it is not retried on the next probe.
        f.settle().await;
        assert_eq!(f.github.merges().len(), 1);
    }

    fn conflict_attempt(f: &Fixture, before: &str, base: &str) -> String {
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(&f.candidate.work_item_id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger(base)
                .head_sha_before(before)
                .build(),
        )
        .unwrap()
        .unwrap()
        .id
    }

    fn ci_attempt(f: &Fixture, before: &str) -> String {
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(&f.candidate.work_item_id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger(before)
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap()
        .id
    }

    const OUTSIDE: &str = "ddddddd4444444444444444444444444444444dd";

    #[tokio::test]
    async fn a_failed_attempt_does_not_account_for_an_outside_push() {
        let f = fixture(APPROVED);
        let requested = f.request_accepted(APPROVED);
        f.attempt_ended();
        let attempt = conflict_attempt(&f, APPROVED, "base");
        f.db.mark_conflict_resolution_failed(&attempt, "worker_gave_up")
            .unwrap();
        f.db.clear_chore_blocked_merge_conflict(&f.candidate.work_item_id, PR)
            .unwrap();
        // Someone outside the engine pushes; the review of that head is clean.
        f.probe(OUTSIDE, "success");
        f.settle().await;

        assert!(f.github.merges().is_empty(), "the approval was for different content");
        let shown = f.on_card().unwrap();
        assert_eq!(shown.id, requested.id);
        assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(
            shown.reason.as_deref(),
            Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
        );
    }

    #[tokio::test]
    async fn an_outside_push_after_a_successful_fix_is_not_merged() {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let attempt = conflict_attempt(&f, APPROVED, "base");
        f.db.mark_conflict_resolution_succeeded(&attempt, Some(FIXED)).unwrap();
        f.probe(OUTSIDE, "success");
        f.settle().await;

        assert!(f.github.merges().is_empty());
        let shown = f.on_card().unwrap();
        assert_eq!(
            shown.reason.as_deref(),
            Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
        );
        assert!(
            shown
                .detail
                .unwrap()
                .contains("beyond what the automatic fixes account for")
        );
    }

    #[tokio::test]
    async fn a_no_op_skip_does_not_clear_an_earlier_fix_nobody_reviewed() {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        // A substantive conflict fix whose review stopped at the cycle cap.
        let conflict = conflict_attempt(&f, APPROVED, "base");
        f.db.mark_conflict_resolution_succeeded(&conflict, Some(FIXED)).unwrap();
        f.observe(FIXED, "fail");
        f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP);
        // CI is red; a pure-rebase CI fix moves the head again and is skipped as a no-op.
        let ci = ci_attempt(&f, FIXED);
        f.db.mark_ci_remediation_succeeded(&ci, Some(RESOLVED)).unwrap();
        f.observe(RESOLVED, "success");
        f.skip_review(RESOLVED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
        f.settle().await;

        assert!(f.github.merges().is_empty(), "the unreviewed change is not laundered");
        let shown = f.on_card().unwrap();
        assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_NO_DECISION));
    }

    #[tokio::test]
    async fn a_no_op_skip_after_a_cleared_fix_is_merged_again() {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let conflict = conflict_attempt(&f, APPROVED, "base");
        f.db.mark_conflict_resolution_succeeded(&conflict, Some(FIXED)).unwrap();
        f.observe(FIXED, "fail");
        f.mark_head_reviewed_clean(FIXED);
        let ci = ci_attempt(&f, FIXED);
        f.db.mark_ci_remediation_succeeded(&ci, Some(RESOLVED)).unwrap();
        f.observe(RESOLVED, "success");
        f.skip_review(RESOLVED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
        f.settle().await;
        assert_eq!(f.github.merges(), [RESOLVED]);
    }

    #[tokio::test]
    async fn a_merge_github_never_answered_is_asked_for_again_on_the_next_settle() {
        let f = fixture(APPROVED);
        let requested = f.request_accepted(APPROVED);
        f.attempt_ended();
        *f.github.unanswered.lock().unwrap() = 1;
        f.settle().await;
        assert_eq!(f.github.merges(), [APPROVED]);
        assert_eq!(
            f.standing().unwrap().id,
            requested.id,
            "an outage does not cancel the click"
        );
        assert!(f.submitted_head().is_none());
        f.settle().await;
        assert_eq!(f.github.merges().len(), 2);
        assert_eq!(f.submitted_head().as_deref(), Some(APPROVED));
        assert_eq!(f.standing().unwrap().automatic_merges, 1);
    }

    #[tokio::test]
    async fn an_outage_that_outlasts_the_bound_ends_the_request_without_blaming_a_refusal() {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        *f.github.unanswered.lock().unwrap() = u32::MAX;
        for _ in 0..MAX_UNANSWERED_REMERGES {
            assert!(f.standing().is_some());
            f.settle().await;
        }
        assert!(f.standing().is_none());
        let shown = f.on_card().unwrap();
        assert_eq!(shown.status, MERGE_INTENT_LAPSED);
        assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_REMERGE_UNANSWERED));
        let sentence = shown.detail.unwrap();
        assert!(sentence.contains("did not answer 5 automatic requests"), "{sentence}");
        assert!(!sentence.contains("refused"), "{sentence}");
    }

    #[tokio::test]
    async fn a_request_already_merged_again_three_times_returns_to_review() {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        f.db.connect()
            .unwrap()
            .execute("UPDATE merge_intents SET automatic_merges = ?1", [MAX_AUTOMATIC_MERGES])
            .unwrap();
        f.settle().await;
        assert!(f.github.merges().is_empty());
        let shown = f.on_card().unwrap();
        assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_REMERGE_LIMIT));
    }

    #[tokio::test]
    async fn a_trunk_product_is_never_merged_through_github() {
        let f = fixture(APPROVED);
        f.db.set_product_merge_mechanism(&f.candidate.product_id, Some("trunk_queue"))
            .unwrap();
        f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(APPROVED))
            .unwrap();
        f.settle().await;
        assert!(f.github.merges().is_empty());
        let shown = f.on_card().unwrap();
        assert_eq!(shown.status, MERGE_INTENT_LAPSED);
        assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_ATTEMPT_ENDED));
    }

    /// A request withdrawn while GitHub is being called must not leave a
    /// merge armed that nobody is asking for.
    #[tokio::test]
    async fn a_request_that_ends_while_github_is_called_has_its_merge_turned_off() {
        let f = fixture(APPROVED);
        let id = f.candidate.work_item_id.clone();
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let db = f.db.clone();
        let parked = id.clone();
        *f.github.during_merge.lock().unwrap() = Some(Box::new(move || {
            db.park_work_item_as_actor(&parked, true, Some("not now"), "human")
                .unwrap();
        }));
        f.settle().await;

        assert_eq!(f.github.merges(), [APPROVED], "GitHub had already accepted it");
        assert!(f.standing().is_none(), "parking ended the request");
        assert!(f.submitted_head().is_none(), "the merge is not recorded as wanted");
        assert!(
            f.db.list_pending_merge_disarms()
                .unwrap()
                .iter()
                .any(|pending| pending.work_item_id == id),
            "the poller is left to turn the unwanted merge off"
        );
        assert_eq!(f.on_card().unwrap().reason.as_deref(), Some("parked"));
    }
}
