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
use crate::work::{MergeIntentCiFixDecline, PendingMergeCheck, WorkDb};
use crate::{OpenPrMergeability, PrLifecycleState, RequiredCheckFailure};
use boss_execution_contracts::ExecutionPublisher;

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
/// Returns `true` when the parent transitions to `blocked: ci_failure`.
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

enum QueueRequeueOutcome {
    NotApplicable,
    Requeued,
    AlreadyHandled,
    RequeueFailed,
    RepairWithEvidence(String),
}

/// Decide whether this dequeue is the head's one requeue or a later failure,
/// and perform the requeue before any repair row exists. `Requeued` means the
/// caller must not mint a repair; `RepairWithEvidence` carries both queue
/// failures into the ordinary repair path.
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
            PrLifecycleState::Open(open) if open.mergeability == OpenPrMergeability::Clean => {}
            _ => return QueueRequeueOutcome::NotApplicable,
        }
    } else if let Ok(crate::work::WorkItem::Task(task) | crate::work::WorkItem::Chore(task)) =
        work_db.get_work_item(&candidate.work_item_id)
        && task.pr_mergeable_state.as_deref() == Some("conflicting")
    {
        return QueueRequeueOutcome::NotApplicable;
    }
    let event_key = requeue
        .event_created_at
        .map(str::to_owned)
        .unwrap_or_else(|| before_commit_sha.to_owned());
    let failed_checks = encode_failed_checks(failures);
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
            if row.event_key == event_key {
                if matches!(row.status.as_str(), "pending" | "requeued") {
                    return QueueRequeueOutcome::AlreadyHandled;
                }
                return QueueRequeueOutcome::RepairWithEvidence(combine_queue_failure_evidence(
                    &row,
                    failures,
                    before_commit_sha,
                    queue_base_sha,
                    requeue.event_created_at,
                ));
            }
            // The same head failed in a later queue construction. Preserve
            // both constructions' evidence before starting the one repair.
            let evidence = combine_queue_failure_evidence(
                &row,
                failures,
                before_commit_sha,
                queue_base_sha,
                requeue.event_created_at,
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
            return QueueRequeueOutcome::RepairWithEvidence(evidence);
        }
    };
    match requeuer.requeue_same_head(work_db, candidate, pr_head_sha).await {
        Ok(true) => {
            if let Err(err) =
                work_db.mark_merge_queue_requeue_requeued(&row.id, boss_engine_utils::epoch_time::now_epoch_secs())
            {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    ?err,
                    "ci_watch: could not record accepted merge-queue requeue",
                );
            }
            let base_detail = work_db
                .get_task_merge_queue_detail(&candidate.work_item_id)
                .ok()
                .flatten();
            let detail =
                queue_requeue_card_detail(work_db, candidate, pr_head_sha, base_detail.clone()).or(base_detail);
            if let Err(err) =
                work_db.set_task_merge_queue_state(&candidate.work_item_id, Some("queued"), detail.as_deref())
            {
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
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                pr_head_sha,
                queue_commit_sha = before_commit_sha,
                "ci_watch: requeued the unchanged PR head after its first merge-queue CI failure",
            );
            QueueRequeueOutcome::Requeued
        }
        Ok(false) => {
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
