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
/// one while the request stays attached. A parked conflict-fix revision from
/// a failed attempt is re-dispatched here, because the watcher's unique key
/// would otherwise no-op on the same base and head.
///
/// Returns `false` (and records nothing) when the card could not enter the
/// resolving state or the standing merge request could not be recorded, so the
/// caller keeps reporting the refusal.
pub(super) async fn start_conflict_resolution_for_merge(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    event_bus: &EventBus,
    (product_id, work_item_id, pr_url): (&str, &str, &str),
    evidence: ConflictEvidence<'_>,
) -> bool {
    let Some(handoff) = boss_engine_runtime::merge_conflict_handoff::start_resolution_with_intent(
        work_db,
        work_item_id,
        pr_url,
        &evidence,
    ) else {
        return false;
    };
    tracing::info!(
        %work_item_id,
        %pr_url,
        base_branch = %handoff.base_branch,
        resolution_already_running = handoff.resolution_already_running,
        "merge_when_ready: conflict on a merge request; resolution handed to the conflict watcher",
    );
    redispatch_parked_conflict_fix(work_db, work_item_id);
    publisher
        .publish_work_item_changed(product_id, work_item_id, "merge_conflict_resolution_requested")
        .await;
    event_bus.publish(Event::PrReconcileRequested {
        pr_url: pr_url.to_owned(),
    });
    true
}

/// Re-open a parked conflict-fix revision so merge press retries the same
/// attempt instead of waiting for the watcher to insert a colliding row.
fn redispatch_parked_conflict_fix(work_db: &WorkDb, work_item_id: &str) {
    let ids = match work_db.open_conflict_revisions_of_ended_attempts(work_item_id) {
        Ok(ids) => ids,
        Err(err) => {
            tracing::warn!(
                %work_item_id,
                ?err,
                "merge_when_ready: could not list parked conflict-fix revisions"
            );
            return;
        }
    };
    let Some(revision_id) = ids.into_iter().next() else {
        return;
    };
    match work_db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&revision_id)
            .explicit_start(true)
            .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
            .audit_basis("handle_merge_when_ready:retry_conflict_fix")
            .build(),
    ) {
        Ok(execution) => tracing::info!(
            %work_item_id,
            %revision_id,
            execution_id = %execution.id,
            "merge_when_ready: redispatched parked conflict-fix revision"
        ),
        Err(err) => tracing::warn!(
            %work_item_id,
            %revision_id,
            ?err,
            "merge_when_ready: could not redispatch parked conflict-fix revision"
        ),
    }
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
    (product_id, work_item_id, pr_url): (&str, String, String),
    reply_already_sent: bool,
) {
    // The request is recorded already claimed: background settlement leaves it
    // (and the parked submission it resumes) alone while the in-process guard
    // is held, and recovers it automatically if the engine restarts or the
    // task is cancelled.
    let (claim, claim_guard) = match boss_engine_runtime::merge_intent::record_parked_request_claim(
        work_db,
        &work_item_id,
        &pr_url,
    ) {
        Ok((id, guard)) => (Some(id), Some(guard)),
        Err(err) => {
            tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not record the standing merge request");
            (None, None)
        }
    };
    if !reply_already_sent {
        send_response(
            sink,
            request_id,
            FrontendEvent::MergeWhenReadyAccepted {
                work_item_id: work_item_id.clone(),
                pr_url: pr_url.clone(),
                action: merge_when_ready::MergeAction::Requested.as_str().to_owned(),
            },
        );
    }
    redispatch_parked_conflict_fix(work_db, &work_item_id);
    if claim.is_some() {
        server_state
            .publisher
            .publish_work_item_changed(product_id, &work_item_id, "merge_conflict_resolution_requested")
            .await;
    }
    let (server_state, work_db) = (server_state.clone(), work_db.clone());
    let product_id = product_id.to_owned();
    boss_task_scope::spawn(async move {
        let _guard = claim_guard;
        let keep_claim =
            settle_parked_trunk_intent(&server_state, &work_db, product_id.clone(), &work_item_id, &pr_url).await;
        if !keep_claim
            && let Some(claim) = claim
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

/// Returns `true` when the claim should remain durable so background
/// reconciliation completes settlement on a subsequent sweep (e.g. GitHub
/// still reports `mergeable == UNKNOWN` or the probe failed).
async fn settle_parked_trunk_intent(
    server_state: &ServerState,
    work_db: &WorkDb,
    product_id: String,
    work_item_id: &str,
    pr_url: &str,
) -> bool {
    let probe = match server_state.merge_probe.probe(pr_url).await {
        Ok(probe) => probe,
        Err(err) => {
            tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not inspect a queue-parked PR; the merge poller will resolve it");
            return true;
        }
    };
    let boss_engine_merge_poller::PrLifecycleState::Open(open) = &probe.state else {
        tracing::info!(%work_item_id, %pr_url, state = ?probe.state, "merge_when_ready: PR is not open; leaving it to the merge poller");
        return false;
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
        let detail = boss_engine_merge_poller::trunk_merge::optimistic_pending_detail_json_for_task(
            work_db,
            work_item_id,
            boss_github::pr_url::repo_from_pr_url(pr_url),
            probe.base_ref_name.as_deref(),
        );
        if let Err(err) = work_db.set_task_merge_queue_state(work_item_id, Some("queued"), Some(&detail)) {
            tracing::warn!(%work_item_id, ?err, "merge_when_ready: could not show the resubmitted PR as merging");
        }
        server_state
            .publisher
            .publish_work_item_changed(&product_id, work_item_id, "trunk_merge_resubmit_requested")
            .await;
        tracing::info!(%work_item_id, %pr_url, "merge_when_ready: queue-parked PR is mergeable again; resubmitting it to the merge queue");
        return false;
    }
    if open.mergeability == boss_engine_merge_poller::OpenPrMergeability::Unknown && !resolution_live {
        // GitHub has not finished computing mergeability yet: keep the parked
        // Trunk intent and the durable claim so the merge poller either hands
        // off to conflict resolution if it settles to CONFLICTING or marks it
        // awaiting_resubmit if it settles to CLEAN.
        let detail = boss_engine_merge_poller::trunk_merge::optimistic_pending_detail_json_for_task(
            work_db,
            work_item_id,
            boss_github::pr_url::repo_from_pr_url(pr_url),
            probe.base_ref_name.as_deref(),
        );
        if let Err(err) = work_db.set_task_merge_queue_state(work_item_id, Some("queued"), Some(&detail)) {
            tracing::warn!(%work_item_id, ?err, "merge_when_ready: could not show unsettled Trunk request as pending");
        }
        server_state
            .publisher
            .publish_work_item_changed(&product_id, work_item_id, "trunk_merge_unsettled")
            .await;
        tracing::info!(
            %work_item_id,
            %pr_url,
            "merge_when_ready: GitHub mergeability is still UNKNOWN after Trunk refusal; retaining durable reconciliation state",
        );
        return true;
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
    false
}

/// Whether `active` is this PR's Trunk intent, parked because the queue could
/// not take the PR for a conflict.
pub(super) fn is_parked_for_conflict(active: &boss_work_db::TrunkMergeIntent, pr_url: &str) -> bool {
    active.pr_url == pr_url
        && active.last_trunk_state.as_deref()
            == Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrunkRefusalProbe {
    Conflict,
    Unsettled,
    NotConflict,
}

pub(super) fn refusal_may_be_mergeability(err: &boss_trunk_client::TrunkError) -> bool {
    let boss_trunk_client::TrunkError::QueueUnavailable(body) = err else {
        return false;
    };
    let body = body.to_ascii_lowercase();
    [
        "merge conflict",
        "mergeability",
        "not mergeable",
        "cannot merge",
        "could not merge",
    ]
    .iter()
    .any(|phrase| body.contains(phrase))
}

/// Probe GitHub after a Trunk submission refusal to distinguish a conflict or
/// still-computing (`UNKNOWN`) mergeability from a non-conflict refusal.
pub(super) async fn refusal_conflict_probe(server_state: &ServerState, pr_url: &str) -> TrunkRefusalProbe {
    match server_state.merge_probe.probe(pr_url).await.map(|probe| probe.state) {
        Ok(boss_engine_merge_poller::PrLifecycleState::Open(open))
            if open.mergeability == boss_engine_merge_poller::OpenPrMergeability::Conflict =>
        {
            TrunkRefusalProbe::Conflict
        }
        Ok(boss_engine_merge_poller::PrLifecycleState::Open(open))
            if open.mergeability == boss_engine_merge_poller::OpenPrMergeability::Unknown =>
        {
            TrunkRefusalProbe::Unsettled
        }
        _ => TrunkRefusalProbe::NotConflict,
    }
}

/// Handle a Merge press on a card already known to have a merge conflict
/// (`blocked` on `merge_conflict`, or `in_review` with `pr_mergeable_state ==
/// "conflicting"`), respecting the product's merge mechanism (Direct vs
/// TrunkQueue) and the open-revision confirmation snapshot.
pub(super) async fn handle_blocked_conflict_merge(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    sink: &Arc<SessionSink>,
    request_id: &str,
    (product_id, work_item_id, pr_url): (&str, String, String),
    mechanism: boss_engine_runtime::merge_mechanism::MergeMechanism,
    confirmed_now: &[boss_protocol::OpenMergeRevision],
) {
    handle_known_conflict_merge(
        server_state,
        work_db,
        (sink, request_id),
        (product_id, work_item_id, pr_url),
        mechanism,
        (confirmed_now, merge_when_ready::MergeAction::Requested),
    )
    .await;
}

pub(super) async fn handle_known_conflict_merge(
    server_state: &Arc<ServerState>,
    work_db: &Arc<WorkDb>,
    (sink, request_id): (&Arc<SessionSink>, &str),
    (product_id, work_item_id, pr_url): (&str, String, String),
    mechanism: boss_engine_runtime::merge_mechanism::MergeMechanism,
    (confirmed_now, accepted_action): (&[boss_protocol::OpenMergeRevision], merge_when_ready::MergeAction),
) {
    if !work_db.product_auto_pr_maintenance_enabled(product_id).unwrap_or(true) {
        super::review::refuse_merge_when_ready(
            sink,
            request_id,
            &work_item_id,
            super::review::AUTO_PR_MAINTENANCE_DISABLED_FOR_CONFLICT.to_owned(),
        );
        return;
    }
    match mechanism {
        boss_engine_runtime::merge_mechanism::MergeMechanism::Direct => {
            let confirmation = match work_db.remember_confirmed_merge_revisions(&work_item_id, &pr_url, confirmed_now) {
                Ok(confirmation) => confirmation,
                Err(err) => {
                    super::review::refuse_merge_when_ready(
                        sink,
                        request_id,
                        &work_item_id,
                        super::review::merge_error(
                            &work_item_id,
                            Some(&pr_url),
                            super::review::MERGE_REQUEST_SAVE_FAILED,
                            &err,
                        ),
                    );
                    return;
                }
            };
            let started = start_conflict_resolution_for_merge(
                work_db,
                server_state.publisher.as_ref(),
                &server_state.event_bus,
                (product_id, &work_item_id, &pr_url),
                ConflictEvidence {
                    confirmed: true,
                    base_branch: None,
                    head_sha: None,
                },
            )
            .await;
            let confirmation_kept = started
                && work_db
                    .attach_confirmed_merge_revisions(&work_item_id, &pr_url, &confirmation)
                    .unwrap_or(false);
            if !confirmation_kept {
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
            }
            if started {
                send_response(
                    sink,
                    request_id,
                    FrontendEvent::MergeWhenReadyAccepted {
                        work_item_id,
                        pr_url,
                        action: accepted_action.as_str().to_owned(),
                    },
                );
            } else {
                super::review::refuse_merge_when_ready(
                    sink,
                    request_id,
                    &work_item_id,
                    super::review::MERGE_REQUEST_SAVE_FAILED.to_owned(),
                );
            }
        }
        boss_engine_runtime::merge_mechanism::MergeMechanism::TrunkQueue { target_branch } => {
            if let Err(err) = super::review_ci_rebase::ensure_trunk_intent_superseded_by_conflict(
                work_db,
                &work_item_id,
                &pr_url,
                &target_branch,
            ) {
                super::review::refuse_merge_when_ready(sink, request_id, &work_item_id, err);
                return;
            }
            resume_trunk_conflict_resolution(
                server_state,
                work_db,
                sink,
                request_id,
                (product_id, work_item_id, pr_url),
                false,
            )
            .await;
        }
    }
}
