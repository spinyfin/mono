//! A Merge gesture on a PR that conflicts: start resolving it and keep the
//! person's request standing, instead of reporting the conflict back.

use super::*;

pub(super) use boss_engine_runtime::merge_conflict_handoff::ConflictEvidence;

/// Start resolving the merge conflict on `pr_url` because a merge was
/// requested for it, keep the request standing so the merge continues once
/// the conflict is resolved, and wake the merge poller so the resolution
/// starts on its next pass rather than its next sweep. Returns `true` when
/// the request was kept for resolution.
///
/// This hands the conflict to the same path a deferred conflict takes (the
/// card's resolving state plus a standing merge request, which the conflict
/// watcher turns into a revision and the merge poller continues from). It
/// never creates a revision itself: the watcher does, and it declines when
/// one is already running or queued, so a repeated press never duplicates
/// one while the request stays attached.
///
/// Returns `false` (and records nothing) when the card could not enter the
/// resolving state, so the caller keeps reporting the refusal.
pub(super) async fn start_conflict_resolution_for_merge(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    event_bus: &EventBus,
    (product_id, work_item_id, pr_url): (&str, &str, &str),
    evidence: ConflictEvidence<'_>,
) -> bool {
    let Some(handoff) =
        boss_engine_runtime::merge_conflict_handoff::start_resolution(work_db, work_item_id, pr_url, &evidence)
    else {
        return false;
    };
    // GitHub refused the submission, so there is no accepted head to record:
    // the request is for the PR as the merge poller last saw it.
    if !super::review::remember_merge_request(work_db, work_item_id, pr_url, None) {
        // The card is resolving but no request stands to continue from, so
        // the caller keeps reporting the refusal rather than accepting.
        return false;
    }
    tracing::info!(
        %work_item_id,
        %pr_url,
        base_branch = %handoff.base_branch,
        resolution_already_running = handoff.resolution_already_running,
        "merge_when_ready: conflict on a merge request; resolution handed to the conflict watcher",
    );
    publisher
        .publish_work_item_changed(product_id, work_item_id, "merge_conflict_resolution_requested")
        .await;
    event_bus.publish(Event::PrReconcileRequested {
        pr_url: pr_url.to_owned(),
    });
    true
}

/// A Merge press on a PR whose Trunk intent is parked (`superseded by
/// conflict`) because the queue could not take it for a conflict. It keeps the
/// person's request standing and reports it as accepted, then settles what the
/// parked intent is waiting for:
///
/// - the PR still conflicts, or a conflict resolution is already running or
///   queued: make sure the conflict lane has exactly one resolution (the same
///   entry point the queue poller uses when it evicts a PR, which adds nothing
///   when one is already live). The resolution's landing resubmits the PR.
/// - GitHub reads the PR as mergeable and nothing is resolving it (the
///   conflict was fixed by a later push, or the lane never started): mark the
///   intent awaiting resubmit so the queue poller submits it to Trunk again.
///   The press is a fresh approval of the PR as it is now, which is why the
///   head the queue first rejected does not matter here. If Trunk rejects it
///   again, the eviction goes back to the conflict lane as usual.
pub(super) async fn resume_trunk_conflict_resolution(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    sink: &Arc<SessionSink>,
    request_id: &str,
    product_id: &str,
    work_item_id: String,
    pr_url: String,
) {
    // The request is recorded already claimed: background settlement leaves it
    // (and the parked submission it resumes) alone until the probe below has
    // decided what the parked submission is waiting for.
    let claim = match work_db.record_claimed_merge_intent(&work_item_id, &pr_url) {
        Ok(intent) => Some(intent.id),
        Err(err) => {
            tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not record the standing merge request");
            None
        }
    };
    send_response(
        sink,
        request_id,
        FrontendEvent::MergeWhenReadyAccepted {
            work_item_id: work_item_id.clone(),
            pr_url: pr_url.clone(),
            action: merge_when_ready::MergeAction::Requested.as_str().to_owned(),
        },
    );
    if claim.is_some() {
        server_state
            .publisher
            .publish_work_item_changed(product_id, &work_item_id, "merge_conflict_resolution_requested")
            .await;
    }
    let (server_state, work_db) = (server_state.clone(), work_db.clone());
    let product_id = product_id.to_owned();
    boss_task_scope::spawn(async move {
        settle_parked_trunk_intent(&server_state, &work_db, product_id.clone(), &work_item_id, &pr_url).await;
        if let Some(claim) = claim
            && let Err(err) = work_db.release_merge_intent_claim(&claim)
        {
            tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not lift the claim on a settled merge request");
        }
        server_state
            .publisher
            .publish_work_item_changed(&product_id, &work_item_id, "trunk_merge_request_settled")
            .await;
        server_state.event_bus.publish(Event::PrReconcileRequested { pr_url });
    });
}

async fn settle_parked_trunk_intent(
    server_state: &ServerState,
    work_db: &WorkDb,
    product_id: String,
    work_item_id: &str,
    pr_url: &str,
) {
    let probe = match server_state.merge_probe.probe(pr_url).await {
        Ok(probe) => probe,
        Err(err) => {
            tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not inspect a queue-parked PR; the merge poller will resolve it");
            return;
        }
    };
    let boss_engine_merge_poller::PrLifecycleState::Open(open) = &probe.state else {
        tracing::info!(%work_item_id, %pr_url, state = ?probe.state, "merge_when_ready: PR is not open; leaving it to the merge poller");
        return;
    };
    let resolution_live = work_db.has_live_conflict_revision_for_pr(pr_url).unwrap_or(true);
    if open.mergeability == boss_engine_merge_poller::OpenPrMergeability::Clean && !resolution_live {
        boss_engine_merge_poller::trunk_merge::mark_trunk_intent_awaiting_resubmit(
            work_db,
            work_item_id,
            &[boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT],
        );
        // Show the card as merging at once; the queue poller owns the state
        // from its next sweep, once it has resubmitted the PR.
        let detail = boss_engine_merge_poller::trunk_merge::optimistic_pending_detail_json();
        if let Err(err) = work_db.set_task_merge_queue_state(work_item_id, Some("queued"), Some(&detail)) {
            tracing::warn!(%work_item_id, ?err, "merge_when_ready: could not show the resubmitted PR as merging");
        }
        server_state
            .publisher
            .publish_work_item_changed(&product_id, work_item_id, "trunk_merge_resubmit_requested")
            .await;
        tracing::info!(%work_item_id, %pr_url, "merge_when_ready: queue-parked PR is mergeable again; resubmitting it to the merge queue");
        return;
    }
    // Show the card as resolving, with no error banner, before the conflict
    // lane takes over; the queue poller keeps ownership of the resubmission.
    let projected = boss_engine_runtime::merge_conflict_handoff::start_resolution(
        work_db,
        work_item_id,
        pr_url,
        &ConflictEvidence {
            confirmed: true,
            base_branch: probe.base_ref_name.as_deref(),
        },
    );
    if projected.is_some() {
        server_state
            .publisher
            .publish_work_item_changed(&product_id, work_item_id, "merge_conflict_resolution_requested")
            .await;
    }
    let candidate = boss_work_db::PendingMergeCheck {
        work_item_id: work_item_id.to_owned(),
        product_id,
        pr_url: pr_url.to_owned(),
    };
    let handoff = boss_engine_runtime::conflict_watch::on_queue_conflict_eviction(
        work_db,
        server_state.publisher.as_ref(),
        &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        &candidate,
        &probe,
        None,
    )
    .await;
    tracing::info!(%work_item_id, %pr_url, ?handoff, "merge_when_ready: conflict resolution requested for a queue-parked PR");
}

/// Whether `active` is this PR's Trunk intent, parked because the queue could
/// not take the PR for a conflict.
pub(super) fn is_parked_for_conflict(active: &boss_work_db::TrunkMergeIntent, pr_url: &str) -> bool {
    active.pr_url == pr_url
        && active.last_trunk_state.as_deref()
            == Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
}
