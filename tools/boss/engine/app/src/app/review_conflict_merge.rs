//! A Merge gesture on a PR that conflicts: start resolving it and keep the
//! person's request standing, instead of reporting the conflict back.

use super::*;

/// What a Merge gesture knows about a conflict on its PR.
pub(super) struct ConflictEvidence<'a> {
    /// The conflict is established (GitHub's mergeability before the request,
    /// or its typed refusal of it). Otherwise resolution starts only for a
    /// conflict the ledger was already holding back.
    pub(super) confirmed: bool,
    /// The PR's base branch when the caller knows it.
    pub(super) base_branch: Option<&'a str>,
}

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
/// Only the request that GitHub refused needs this: an accepted one is
/// recorded as a merge intent, which the conflict watcher already treats as
/// the PR being ready.
pub(super) async fn start_conflict_resolution_for_merge(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    event_bus: &EventBus,
    (product_id, work_item_id, pr_url): (&str, &str, &str),
    evidence: ConflictEvidence<'_>,
) -> bool {
    let deferral = match work_db.open_conflict_deferral(work_item_id) {
        Ok(deferral) => deferral.filter(|deferral| deferral.pr_url == pr_url),
        Err(err) => {
            tracing::warn!(%work_item_id, ?err, "merge_when_ready: could not read the deferred conflict");
            None
        }
    };
    if deferral.is_none() && !evidence.confirmed {
        return false;
    }
    let base_branch = deferral
        .as_ref()
        .map(|deferral| deferral.base_branch.as_str())
        .filter(|base| !base.is_empty())
        .or(evidence.base_branch.filter(|base| !base.is_empty()))
        .map(str::to_owned)
        .or_else(|| {
            work_db
                .latest_conflict_attempt_for_work_item(work_item_id)
                .ok()
                .flatten()
                .filter(|attempt| attempt.pr_url == pr_url && !attempt.base_branch.is_empty())
                .map(|attempt| attempt.base_branch)
        })
        .unwrap_or_else(|| "main".to_owned());
    let started = match work_db.start_merge_conflict_resolution(work_item_id, pr_url, &base_branch) {
        Ok(started) => started,
        Err(err) => {
            tracing::warn!(%work_item_id, ?err, "merge_when_ready: could not retain merge request for resolution");
            false
        }
    };
    if !started && deferral.is_some() {
        return false;
    }
    if deferral.is_some()
        && let Err(err) = work_db.end_conflict_deferral(work_item_id, boss_work_db::ConflictDeferralEnd::MergeRequested)
    {
        // The durable request also releases deferral on the next watcher pass.
        tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: deferred conflict will be released by the poller");
    }
    // GitHub refused the submission, so there is no accepted head to record:
    // the request is for the PR as the merge poller last saw it.
    let remembered = super::review::remember_merge_request(work_db, work_item_id, pr_url, None);
    if !started && !remembered {
        return false;
    }
    tracing::info!(
        %work_item_id,
        %pr_url,
        %base_branch,
        resolution_already_running = work_db.has_live_conflict_revision_for_pr(pr_url).unwrap_or(false),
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
    let remembered = super::review::remember_merge_request(work_db, &work_item_id, &pr_url, None);
    send_response(
        sink,
        request_id,
        FrontendEvent::MergeWhenReadyAccepted {
            work_item_id: work_item_id.clone(),
            pr_url: pr_url.clone(),
            action: merge_when_ready::MergeAction::Requested.as_str().to_owned(),
        },
    );
    if remembered {
        server_state
            .publisher
            .publish_work_item_changed(product_id, &work_item_id, "merge_conflict_resolution_requested")
            .await;
    }
    let (server_state, work_db) = (server_state.clone(), work_db.clone());
    let product_id = product_id.to_owned();
    boss_task_scope::spawn(async move {
        settle_parked_trunk_intent(&server_state, &work_db, product_id, &work_item_id, &pr_url).await;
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
        server_state
            .publisher
            .publish_work_item_changed(&product_id, work_item_id, "trunk_merge_resubmit_requested")
            .await;
        tracing::info!(%work_item_id, %pr_url, "merge_when_ready: queue-parked PR is mergeable again; resubmitting it to the merge queue");
        return;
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
