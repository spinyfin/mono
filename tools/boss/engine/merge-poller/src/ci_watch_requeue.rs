//! The one-requeue policy for a failed GitHub merge-queue construction.
//!
//! The first failed construction for a PR head goes back through the
//! standing merge request; only a second failure mints a repair. Kept out of
//! `ci_watch.rs` so the shared queue-side failure path stays reviewable.

use crate::ci_watch::{
    QueueSideFailureEpisode, QueueSideFailureEvidence, encode_failed_checks, end_merge_intent_if_ci_fix_declined,
    merge_queue_rebounce_discriminator, on_queue_side_failure_detected_with_evidence,
    report_merge_queue_requeue_failure,
};
use crate::work::{MergeIntentCiFixDecline, MergeQueueRequeue, PendingMergeCheck, WorkDb, WorkItem};
use crate::{OpenPrMergeability, PrLifecycleState, RequiredCheckFailure};
use boss_execution_contracts::ExecutionPublisher;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// One failed GitHub merge-queue construction, with the dequeue-event
/// identity and live probe needed for the one-requeue decision.
#[derive(Clone, Copy)]
pub struct MergeQueueRebounceEvent<'a> {
    pub pr_head_sha: &'a str,
    pub queue_commit_sha: &'a str,
    pub queue_base_sha: Option<&'a str>,
    pub failures: &'a [RequiredCheckFailure],
    pub requeue: crate::queue_ci_contract::QueueRequeueContext<'a>,
}

/// Process-local submissions that have claimed their durable row but have not
/// finished calling GitHub. A second observation in this process must not
/// treat the pending row as abandoned and enqueue it again.
fn in_flight_requeues() -> &'static Mutex<HashSet<String>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

fn in_flight_key(work_item_id: &str, pr_head_sha: &str) -> String {
    format!("{work_item_id}\u{0}{pr_head_sha}")
}

fn lock_in_flight() -> std::sync::MutexGuard<'static, HashSet<String>> {
    in_flight_requeues()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct InFlightRequeue {
    key: String,
}

impl InFlightRequeue {
    fn claim(work_item_id: &str, pr_head_sha: &str) -> Option<Self> {
        let key = in_flight_key(work_item_id, pr_head_sha);
        if !lock_in_flight().insert(key.clone()) {
            return None;
        }
        Some(Self { key })
    }

    fn is_pending(work_item_id: &str, pr_head_sha: &str) -> bool {
        lock_in_flight().contains(&in_flight_key(work_item_id, pr_head_sha))
    }
}

impl Drop for InFlightRequeue {
    fn drop(&mut self) {
        lock_in_flight().remove(&self.key);
    }
}

fn event_timestamp(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.timestamp())
}

fn stored_event_timestamp(row: &MergeQueueRequeue) -> Option<i64> {
    event_timestamp(&row.event_key).or_else(|| row.created_at.parse::<i64>().ok())
}

/// A second queue failure is only "later" when its dequeue event is newer
/// than the event already recorded. Events are replayed newest first, so an
/// older, still-unhandled event must not consume the retry.
fn event_is_later(row: &MergeQueueRequeue, event_created_at: Option<&str>, event_key: &str) -> bool {
    let observed = event_created_at
        .and_then(event_timestamp)
        .or_else(|| event_timestamp(event_key));
    match (observed, stored_event_timestamp(row)) {
        (Some(observed), Some(stored)) => observed > stored,
        _ => false,
    }
}

/// Whether the claimed requeue is actually live: GitHub reports the PR back in
/// the queue, or the merge-intent ledger holds an active submission for this
/// head. The stored card is only used when no live probe was available.
fn requeue_is_live(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    pr_head_sha: &str,
    probe: Option<&boss_observation_contracts::PrLifecycleProbe>,
) -> bool {
    if probe.is_some_and(|probe| probe.in_merge_queue) {
        return true;
    }
    if work_db
        .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .ok()
        .flatten()
        .is_some_and(|intent| intent.head_sha == pr_head_sha)
    {
        return true;
    }
    if probe.is_none()
        && let Ok(WorkItem::Task(task) | WorkItem::Chore(task)) = work_db.get_work_item(&candidate.work_item_id)
    {
        return task.merge_queue_state.as_deref() == Some("queued");
    }
    false
}

fn mark_requeue_accepted(work_db: &WorkDb, row_id: &str) -> anyhow::Result<Option<MergeQueueRequeue>> {
    work_db.mark_merge_queue_requeue_requeued(row_id, boss_engine_utils::epoch_time::now_epoch_secs())
}

/// Show a confirmed requeue on the card and publish the change. The durable
/// row must already be `requeued`.
async fn show_requeue_accepted(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    pr_head_sha: &str,
) {
    let base_detail = work_db
        .get_task_merge_queue_detail(&candidate.work_item_id)
        .ok()
        .flatten();
    let detail = queue_requeue_card_detail(work_db, candidate, pr_head_sha, base_detail.clone()).or(base_detail);
    if let Err(err) = work_db.set_task_merge_queue_state(&candidate.work_item_id, Some("queued"), detail.as_deref()) {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            ?err,
            "ci_watch: could not show the merge-queue requeue on the card",
        );
    }
    publisher
        .publish_work_item_changed(
            &candidate.product_id,
            &candidate.work_item_id,
            "merge_queue_requeued_after_failure",
        )
        .await;
}

/// Entry point for merge-queue rebounce detection.
///
/// Called from `merge_poller::sweep` when a `RemovedFromMergeQueueEvent`
/// with `reason=FAILED_CHECKS` is detected for an `in_review` PR.
/// Unlike [`on_ci_failure_detected`], the PR's own per-branch CI is
/// green; the failure is on the **synthetic merge commit**
/// (`before_commit_sha`) that GitHub assembled when the PR was in the
/// queue. The worker must look at *that* SHA's CI logs, rebase onto
/// current `main`, and re-enqueue after pushing.
///
/// The first failed construction for a PR head is retried once through the
/// standing merge request; only a second failure starts a repair. Both
/// failures' evidence is retained on the repair.
///
/// Returns `true` when this dequeue was handled by requeueing the unchanged
/// head, or when the parent transitions to `blocked: ci_failure` for a repair.
/// `false` means the event was already handled, deferred, or declined. The
/// caller's queue-failure metric therefore counts requeues as well as repairs.
pub async fn on_merge_queue_rebounce_detected(
    work_db: &WorkDb,
    context: crate::queue_ci_contract::DetectionContext<'_>,
    candidate: &PendingMergeCheck,
    pr_head_sha: &str,
    before_commit_sha: &str,
    queue_base_sha: Option<&str>,
    failures: &[RequiredCheckFailure],
) -> bool {
    on_merge_queue_rebounce_detected_with_context(
        work_db,
        context,
        candidate,
        MergeQueueRebounceEvent {
            pr_head_sha,
            queue_commit_sha: before_commit_sha,
            queue_base_sha,
            failures,
            requeue: crate::queue_ci_contract::QueueRequeueContext::default(),
        },
    )
    .await
}

/// [`on_merge_queue_rebounce_detected`] with the live probe, dequeue-event
/// identity, and standing-merge-request submit path needed to retry the
/// unchanged head once before minting a repair.
pub async fn on_merge_queue_rebounce_detected_with_context(
    work_db: &WorkDb,
    context: crate::queue_ci_contract::DetectionContext<'_>,
    candidate: &PendingMergeCheck,
    event: MergeQueueRebounceEvent<'_>,
) -> bool {
    let publisher = context.publisher;
    let pr_head_sha = event.pr_head_sha;
    let before_commit_sha = event.queue_commit_sha;
    let queue_base_sha = event.queue_base_sha;
    let failures = event.failures;
    match work_db.ci_remediation_exists_for_merge_queue_episode(&candidate.work_item_id, pr_head_sha, before_commit_sha)
    {
        Ok(true) => {
            end_merge_intent_if_ci_fix_declined(work_db, candidate, MergeIntentCiFixDecline::EpisodeAlreadyHandled);
            return false;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(?err, "failed to inspect merge-queue episode; deferring detection");
            return false;
        }
    }
    let mut repair_evidence = None;
    match maybe_requeue_after_queue_failure(work_db, publisher, candidate, event).await {
        QueueRequeueOutcome::NotApplicable | QueueRequeueOutcome::RequeueFailed => {}
        QueueRequeueOutcome::Deferred => return false,
        QueueRequeueOutcome::Requeued => return true,
        QueueRequeueOutcome::AlreadyHandled => return false,
        QueueRequeueOutcome::RepairWithEvidence(evidence) => repair_evidence = Some(evidence),
    }
    let discriminator = merge_queue_rebounce_discriminator(pr_head_sha);
    on_queue_side_failure_detected_with_evidence(
        work_db,
        publisher,
        context.fetcher,
        candidate,
        None,
        QueueSideFailureEpisode {
            // Keep rebounces disjoint from ordinary `pr_branch_ci` rows,
            // whose UNIQUE key also uses a raw PR head SHA. The raw head is
            // still retained as the event's provenance for the reaper and
            // suppression migration below.
            discriminator: &discriminator,
            suppression_discriminator: pr_head_sha,
            before_commit_sha: Some(before_commit_sha),
            queue_base_sha,
            failure_kind: "merge_queue_rebounce",
            labels: &[],
        },
        QueueSideFailureEvidence {
            failures,
            encoded_override: repair_evidence.as_deref(),
        },
    )
    .await
}

#[derive(Debug)]
enum QueueRequeueOutcome {
    NotApplicable,
    Deferred,
    Requeued,
    AlreadyHandled,
    RequeueFailed,
    RepairWithEvidence(String),
}

/// Decide whether this dequeue is the head's one requeue or a later failure,
/// and perform the requeue before any repair row exists. `Requeued` means the
/// caller must not mint a repair; `RepairWithEvidence` carries both queue
/// failures into the ordinary repair path.
///
/// The durable row is consulted before any eligibility gate: a replayed event
/// that already consumed (or is consuming) the head's one requeue must never
/// become a repair just because the live probe, kill switch, or request state
/// changed since. The gates apply only when claiming a new allowance.
async fn maybe_requeue_after_queue_failure(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    event: MergeQueueRebounceEvent<'_>,
) -> QueueRequeueOutcome {
    let MergeQueueRebounceEvent {
        pr_head_sha,
        queue_commit_sha: before_commit_sha,
        queue_base_sha,
        failures,
        requeue,
    } = event;
    let event_key = requeue
        .event_created_at
        .map(str::to_owned)
        .unwrap_or_else(|| before_commit_sha.to_owned());

    match work_db.merge_queue_requeue_for_head(&candidate.work_item_id, pr_head_sha) {
        Ok(Some(row)) => {
            return handle_existing_requeue(work_db, publisher, candidate, row, event).await;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "ci_watch: could not read the merge-queue requeue; using the repair path",
            );
            return QueueRequeueOutcome::RequeueFailed;
        }
    }

    if !publisher.feature_flag_enabled(crate::MERGE_QUEUE_REQUEUE_AFTER_FAILURE.name) {
        return QueueRequeueOutcome::NotApplicable;
    }
    let Some(requeuer) = requeue.requeuer else {
        return QueueRequeueOutcome::NotApplicable;
    };
    match work_db.active_merge_intent_is_requested_by_person(&candidate.work_item_id, &candidate.pr_url) {
        Ok(Some(true)) => {}
        Ok(_) => return QueueRequeueOutcome::NotApplicable,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "ci_watch: could not read the merge request; using the repair path",
            );
            return QueueRequeueOutcome::NotApplicable;
        }
    }
    let current_head = requeue
        .current_probe
        .and_then(|probe| probe.head_ref_oid.clone())
        .or_else(|| {
            work_db
                .get_pr_status_snapshot(&candidate.work_item_id)
                .ok()
                .flatten()
                .and_then(|snapshot| snapshot.head_sha)
        });
    if let Some(current_head) = current_head.as_deref()
        && current_head != pr_head_sha
    {
        return QueueRequeueOutcome::NotApplicable;
    }
    if let Some(probe) = requeue.current_probe {
        match &probe.state {
            PrLifecycleState::Open(open) => match open.mergeability {
                OpenPrMergeability::Clean => {}
                OpenPrMergeability::Conflict => return QueueRequeueOutcome::NotApplicable,
                OpenPrMergeability::Unknown => return QueueRequeueOutcome::Deferred,
            },
            _ => return QueueRequeueOutcome::NotApplicable,
        }
    } else if let Ok(WorkItem::Task(task) | WorkItem::Chore(task)) = work_db.get_work_item(&candidate.work_item_id)
        && task.pr_mergeable_state.as_deref() == Some("conflicting")
    {
        return QueueRequeueOutcome::NotApplicable;
    }

    let failed_checks = encode_failed_checks(failures);
    // Claim the process-local in-flight slot before the durable row so two
    // concurrent sweeps cannot both submit this head. The guard lives until
    // the GitHub call and its bookkeeping finish.
    let Some(_in_flight) = InFlightRequeue::claim(&candidate.work_item_id, pr_head_sha) else {
        return QueueRequeueOutcome::AlreadyHandled;
    };
    let claim = match work_db.claim_merge_queue_requeue(
        crate::work::MergeQueueRequeueInsertInput::builder()
            .work_item_id(&candidate.work_item_id)
            .pr_url(&candidate.pr_url)
            .pr_head_sha(pr_head_sha)
            .maybe_queue_commit_sha(Some(before_commit_sha.to_owned()))
            .maybe_queue_base_sha(queue_base_sha.map(str::to_owned))
            .failed_checks(failed_checks)
            .event_key(event_key.clone())
            .build(),
    ) {
        Ok(claim) => claim,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "ci_watch: could not record merge-queue requeue; using the repair path",
            );
            return QueueRequeueOutcome::RequeueFailed;
        }
    };
    let row = match claim {
        crate::work::MergeQueueRequeueClaim::Claimed(row) => row,
        crate::work::MergeQueueRequeueClaim::Existing(row) => {
            // Another sweep inserted the row between our read and claim. Let
            // the normal existing-row reconciliation decide; our in-flight
            // guard must not make it look like this process is submitting.
            drop(_in_flight);
            return handle_existing_requeue(work_db, publisher, candidate, row, event).await;
        }
    };
    match requeuer.requeue_same_head(work_db, candidate, pr_head_sha).await {
        Ok(crate::queue_ci_contract::QueueRequeueSubmission::Submitted) => {
            if let Err(err) = mark_requeue_accepted(work_db, &row.id) {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "ci_watch: could not record accepted merge-queue requeue",
                );
            }
            show_requeue_accepted(work_db, publisher, candidate, pr_head_sha).await;
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                queue_commit_sha = before_commit_sha,
                "ci_watch: requeued the unchanged PR head after its first merge-queue CI failure",
            );
            QueueRequeueOutcome::Requeued
        }
        Ok(crate::queue_ci_contract::QueueRequeueSubmission::HeldForBaseUpdate) => {
            if let Err(err) =
                work_db.mark_merge_queue_requeue_held(&row.id, "the request's base is being updated first")
            {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "ci_watch: could not record the held merge-queue requeue",
                );
            }
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                "ci_watch: the merge-queue requeue waits for the request's base update",
            );
            QueueRequeueOutcome::AlreadyHandled
        }
        Ok(crate::queue_ci_contract::QueueRequeueSubmission::NoActiveRequest) => {
            let message = "the merge request was not submitted".to_owned();
            let _ = work_db.mark_merge_queue_requeue_failed(&row.id, &message);
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                "ci_watch: merge-queue requeue was not submitted; using the repair path",
            );
            report_merge_queue_requeue_failure(work_db, publisher, candidate, &message).await;
            QueueRequeueOutcome::RequeueFailed
        }
        Ok(crate::queue_ci_contract::QueueRequeueSubmission::RequestEnded) => {
            let _ = work_db.mark_merge_queue_requeue_request_ended(&row.id);
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                "ci_watch: the merge request ended while the queue requeue was in flight",
            );
            QueueRequeueOutcome::AlreadyHandled
        }
        Err(err) => {
            let message = format!("{err:#}");
            let _ = work_db.mark_merge_queue_requeue_failed(&row.id, &message);
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                error = %message,
                "ci_watch: merge-queue requeue failed; using the repair path",
            );
            report_merge_queue_requeue_failure(work_db, publisher, candidate, &message).await;
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "merge_queue_requeue_failed",
                )
                .await;
            QueueRequeueOutcome::RequeueFailed
        }
    }
}

/// Reconcile an observation against the head's durable requeue row. This runs
/// before any eligibility gate: an already-handled event must not become a
/// repair because the live probe, kill switch, or request state has changed.
async fn handle_existing_requeue(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    row: MergeQueueRequeue,
    event: MergeQueueRebounceEvent<'_>,
) -> QueueRequeueOutcome {
    let pr_head_sha = event.pr_head_sha;
    let before_commit_sha = event.queue_commit_sha;
    let queue_base_sha = event.queue_base_sha;
    let failures = event.failures;
    let event_key = event
        .requeue
        .event_created_at
        .map(str::to_owned)
        .unwrap_or_else(|| before_commit_sha.to_owned());

    // A submission in this process is not an abandoned claim. Its own task
    // will record the outcome; a concurrent observation must not enqueue or
    // repair underneath it.
    if InFlightRequeue::is_pending(&candidate.work_item_id, pr_head_sha) {
        return QueueRequeueOutcome::AlreadyHandled;
    }

    let mut row = row;
    if row.status == "pending" {
        if requeue_is_live(work_db, candidate, pr_head_sha, event.requeue.current_probe) {
            match mark_requeue_accepted(work_db, &row.id) {
                Ok(Some(updated)) => row = updated,
                Ok(None) => return QueueRequeueOutcome::AlreadyHandled,
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %candidate.work_item_id,
                        ?err,
                        "ci_watch: could not confirm the recovered merge-queue requeue",
                    );
                    return QueueRequeueOutcome::RequeueFailed;
                }
            }
            show_requeue_accepted(work_db, publisher, candidate, pr_head_sha).await;
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                "ci_watch: recovered a merge-queue requeue claimed before the engine stopped",
            );
        } else {
            let message = "the engine stopped after claiming the merge-queue requeue but before GitHub accepted it";
            match work_db.mark_merge_queue_requeue_failed(&row.id, message) {
                Ok(Some(updated)) => row = updated,
                Ok(None) => return QueueRequeueOutcome::AlreadyHandled,
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %candidate.work_item_id,
                        ?err,
                        "ci_watch: could not record the abandoned merge-queue requeue",
                    );
                    return QueueRequeueOutcome::RequeueFailed;
                }
            }
            report_merge_queue_requeue_failure(work_db, publisher, candidate, message).await;
        }
    }

    if row.event_key == event_key {
        // A failed requeue still owes this dequeue a repair, and creating it
        // can defer for retryable reasons, so every replay takes the repair
        // path. The caller's episode check stops a second repair.
        if row.status == "requeue_failed" {
            return same_dequeue_repair(
                &row,
                failures,
                before_commit_sha,
                queue_base_sha,
                event.requeue.event_created_at,
            );
        }
        return QueueRequeueOutcome::AlreadyHandled;
    }
    if !event_is_later(&row, event.requeue.event_created_at, &event_key) {
        return QueueRequeueOutcome::AlreadyHandled;
    }
    if matches!(row.status.as_str(), "merged" | "merged_after_repair") {
        return QueueRequeueOutcome::AlreadyHandled;
    }
    // A genuinely later failure gets the ordinary repair even when a second
    // submission is no longer eligible, and it carries both failures'
    // evidence. The active-request, head, and mergeability gates apply only
    // to claiming a new requeue allowance.
    let evidence = combine_queue_failure_evidence(
        &row,
        failures,
        before_commit_sha,
        queue_base_sha,
        event.requeue.event_created_at,
    );
    if let Err(err) = work_db.mark_merge_queue_requeue_failed_again(
        &row.id,
        Some(before_commit_sha),
        &encode_failed_checks(failures),
        &event_key,
    ) {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            ?err,
            "ci_watch: could not record the second queue failure",
        );
    }
    QueueRequeueOutcome::RepairWithEvidence(evidence)
}

fn annotate_queue_checks(
    raw: &str,
    queue_commit_sha: Option<&str>,
    queue_base_sha: Option<&str>,
    observed_at: Option<&str>,
) -> Vec<serde_json::Value> {
    let Ok(mut entries) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        return Vec::new();
    };
    for entry in &mut entries {
        if let Some(object) = entry.as_object_mut() {
            object.insert("queue_sha".into(), serde_json::json!(queue_commit_sha));
            object.insert("queue_base_sha".into(), serde_json::json!(queue_base_sha));
            object.insert("queue_observed_at".into(), serde_json::json!(observed_at));
        }
    }
    entries
}

/// Repair evidence when the stored row and this observation are the same
/// dequeue: its checks are listed once. The stored checks stand in when this
/// observation could not fetch any.
fn same_dequeue_repair(
    row: &MergeQueueRequeue,
    failures: &[RequiredCheckFailure],
    queue_commit_sha: &str,
    queue_base_sha: Option<&str>,
    observed_at: Option<&str>,
) -> QueueRequeueOutcome {
    let mut entries = annotate_queue_checks(
        &encode_failed_checks(failures),
        Some(queue_commit_sha),
        queue_base_sha,
        observed_at,
    );
    if entries.is_empty() {
        entries = annotate_queue_checks(
            &row.failed_checks,
            row.queue_commit_sha.as_deref(),
            row.queue_base_sha.as_deref(),
            Some(&row.event_key),
        );
    }
    match serde_json::to_string(&entries) {
        Ok(evidence) if !entries.is_empty() => QueueRequeueOutcome::RepairWithEvidence(evidence),
        _ => QueueRequeueOutcome::NotApplicable,
    }
}

fn combine_queue_failure_evidence(
    first: &crate::work::MergeQueueRequeue,
    failures: &[RequiredCheckFailure],
    queue_commit_sha: &str,
    queue_base_sha: Option<&str>,
    observed_at: Option<&str>,
) -> String {
    let mut entries = annotate_queue_checks(
        &first.failed_checks,
        first.queue_commit_sha.as_deref(),
        first.queue_base_sha.as_deref(),
        Some(&first.event_key),
    );
    let first_had_no_checks = entries.is_empty();
    entries.extend(annotate_queue_checks(
        &encode_failed_checks(failures),
        Some(queue_commit_sha),
        queue_base_sha,
        observed_at,
    ));
    if first_had_no_checks && first.queue_commit_sha.is_some() {
        entries.push(serde_json::json!({
            "name": format!("merge queue construction {}", first.queue_commit_sha.as_deref().unwrap_or_default()),
            "conclusion": "FAILURE",
            "target_url": "",
            "provider": "other",
            "queue_sha": first.queue_commit_sha,
            "queue_base_sha": first.queue_base_sha,
            "queue_observed_at": first.event_key,
        }));
    }
    serde_json::to_string(&entries).unwrap_or_else(|_| encode_failed_checks(failures))
}

pub(crate) fn queue_requeue_card_detail(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    pr_head_sha: &str,
    base_detail: Option<String>,
) -> Option<String> {
    let Some(row) = work_db
        .merge_queue_requeue_card(&candidate.work_item_id, pr_head_sha)
        .ok()
        .flatten()
    else {
        return base_detail;
    };
    let failed_check = serde_json::from_str::<Vec<serde_json::Value>>(&row.failed_checks)
        .ok()
        .and_then(|entries| {
            entries
                .first()
                .and_then(|entry| entry.get("name"))
                .and_then(|name| name.as_str())
                .map(str::to_owned)
        });
    let label = match (row.status.as_str(), failed_check) {
        ("requeued", Some(check)) => format!("Requeued after a merge queue CI failure: {check}"),
        ("requeued", None) => "Requeued after a merge queue CI failure.".to_owned(),
        ("failed_again", Some(check)) => {
            format!("Requeued after a merge queue CI failure; the retry also failed: {check}")
        }
        ("failed_again", None) => "Requeued after a merge queue CI failure; the retry also failed.".to_owned(),
        _ => return None,
    };
    let mut detail = base_detail
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw).ok())
        .unwrap_or_default();
    detail.insert(
        "queue_requeue".into(),
        serde_json::json!({
            "head_sha": row.pr_head_sha,
            "queue_commit_sha": row.queue_commit_sha,
            "status": row.status,
        }),
    );
    detail.insert("status_label".into(), serde_json::Value::String(label));
    serde_json::to_string(&detail).ok()
}
