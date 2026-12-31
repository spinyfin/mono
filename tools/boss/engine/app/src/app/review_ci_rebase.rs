//! Merge-click rebase path for `blocked: ci_failure` / `blocked: ci_failure_exhausted`
//! cards whose PR branch is behind its base.
//!
//! When a PR's CI failed for reasons already fixed on its base branch, clicking
//! Merge reuses [`boss_engine_runtime::conflict_watch::rebase_for_ci_failure_merge`]
//! (the same mechanical rebase rung used for conflicts) rather than building a
//! second rebase path, then arms the merge (`gh pr merge --auto --squash` or
//! Trunk queue) so GitHub / Trunk merges only if CI on the rebased head goes
//! green.

use std::time::Duration;

use super::review::{
    AfterRebaseRecord, DirectMergeArmRequest, TrunkQueueMergeRequest, arm_direct_github_merge,
    handle_trunk_queue_merge, merge_accepted, merge_already_requested, merge_error, merge_storage_error,
    refuse_merge_when_ready_typed, remember_merge_request,
};
use super::*;

/// Publish the durable preparation even if CI polling already cleared the
/// CI block. The optional blocked-detail update never files a failure attention.
pub(super) async fn publish_ci_rebase_progress(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    product_id: &str,
    work_item_id: &str,
    pr_url: &str,
    detail: &str,
    publish_reason: &str,
) {
    if let Err(err) = work_db.set_ci_failure_blocked_detail(work_item_id, pr_url, detail) {
        tracing::warn!(%work_item_id, %err, "could not update CI-rebase progress detail");
    }
    publisher
        .publish_work_item_changed(product_id, work_item_id, publish_reason)
        .await;
}

/// Surface a CI-merge rebase failure on the card, or, when the card has left
/// `ci_failure`, as a PR-bound attention item.
pub(super) async fn surface_ci_rebase_card_detail(
    work_db: &WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    product_id: &str,
    work_item_id: &str,
    pr_url: &str,
    detail: &str,
    publish_reason: &str,
) {
    if let Err(err) = work_db.fail_merge_preparation(
        work_item_id,
        pr_url,
        boss_work_db::MergePreparationFailure::Arming,
        detail,
    ) {
        tracing::error!(%work_item_id, %err, "could not persist ended merge preparation");
    }
    if work_db
        .set_ci_failure_blocked_detail(work_item_id, pr_url, detail)
        .unwrap_or(false)
    {
        publisher
            .publish_work_item_changed(product_id, work_item_id, publish_reason)
            .await;
        return;
    }
    // After the rebase push, CI polling can move the card to `in_review`
    // while `gh pr merge` / Trunk submit is still pending. The CI-blocked
    // detail update then no-ops; file a PR-bound attention item so the
    // failure stays visible.
    if let Err(err) = work_db.create_attention_item(boss_work_db::CreateAttentionItemInput {
        work_item_id: Some(work_item_id.to_owned()),
        kind: boss_engine_storage_values::attention_kinds::CI_MERGE_REBASE_FAILED_ATTENTION_KIND.to_owned(),
        title: "Merge after rebase could not be completed".to_owned(),
        body_markdown: detail.to_owned(),
        execution_id: None,
        status: None,
        resolved_at: None,
    }) {
        tracing::warn!(
            %work_item_id,
            %pr_url,
            ?err,
            "merge_when_ready: failed to file CI-merge rebase attention after card left ci_failure",
        );
    }
    publisher
        .publish_work_item_changed(product_id, work_item_id, publish_reason)
        .await;
}

const REBASED_HEAD_ATTEMPTS: usize = 20;
#[cfg(not(test))]
const REBASED_HEAD_DELAY: Duration = Duration::from_millis(250);
#[cfg(test)]
const REBASED_HEAD_DELAY: Duration = Duration::from_millis(5);

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct CiFailureMergeRebaseContext {
    pub server_state: Arc<ServerState>,
    pub work_db: Arc<WorkDb>,
    pub sink: Arc<dyn super::review::MergeReplySink>,
    pub request_id: String,
    pub product_id: String,
    pub product_name: String,
    pub product_slug: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub blocked_reason: String,
    pub mechanism: boss_engine_runtime::merge_mechanism::MergeMechanism,
    pub confirmed_revisions: Vec<boss_protocol::OpenMergeRevision>,
    pub consented_design_plan: Option<ConsentedDesignPlan>,
    pub caller_expected_head_sha: Option<String>,
}

/// The design plan a person consented to with this Merge click. The rebase
/// path records it as an approval only when the head it is about to arm is
/// still the reviewed one.
pub(super) struct ConsentedDesignPlan {
    pub proposal_id: String,
    pub reviewed_head_sha: String,
    pub surface: &'static str,
}

pub(super) async fn handle_ci_failure_merge_rebase(ctx: CiFailureMergeRebaseContext) {
    let CiFailureMergeRebaseContext {
        server_state,
        work_db,
        sink,
        request_id,
        product_id,
        product_name,
        product_slug,
        work_item_id,
        pr_url,
        blocked_reason,
        mechanism,
        confirmed_revisions,
        consented_design_plan,
        caller_expected_head_sha,
    } = ctx;
    let merge_probe = server_state.merge_probe.clone();
    let cube_client = server_state.cube_client.clone();
    let publisher = server_state.publisher.clone();
    let mechanical_rebase_enabled = server_state
        .feature_flags
        .is_enabled("conflict_ladder_mechanical_rebase");
    let carry_policy = boss_engine_runtime::conflict_ladder::DraftCarryForwardPolicy::from_feature_flags(Some(
        server_state.feature_flags.as_ref(),
    ));

    boss_task_scope::spawn(async move {
        let probe = match merge_probe.probe(&pr_url).await {
            Ok(probe) => probe,
            Err(err) => {
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    boss_client_grpc::ClientMergeRefusalReason::GithubRefused,
                    merge_error(
                        &work_item_id,
                        Some(&pr_url),
                        "This PR could not be checked before updating it; try again.",
                        &err,
                    ),
                );
                return;
            }
        };
        if !matches!(probe.state, boss_engine_merge_poller::PrLifecycleState::Open(_)) {
            refuse_merge_when_ready_typed(
                &sink,
                &request_id,
                &work_item_id,
                boss_client_grpc::ClientMergeRefusalReason::PrClosed,
                merge_error(
                    &work_item_id,
                    Some(&pr_url),
                    "This PR is no longer open, so it cannot be merged.",
                    format!("{:?}", probe.state),
                ),
            );
            return;
        }
        if let Some(ref expected) = caller_expected_head_sha {
            match probe.head_ref_oid.as_deref().filter(|s| !s.is_empty()) {
                None => {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        boss_client_grpc::ClientMergeRefusalReason::HeadUnknown,
                        "Boss has not observed this pull request’s current commit yet; wait a moment and try again."
                            .to_owned(),
                    );
                    return;
                }
                Some(live_head) if live_head != expected.as_str() => {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        boss_client_grpc::ClientMergeRefusalReason::HeadChanged,
                        "This pull request changed since you opened it; review the latest commit and try again."
                            .to_owned(),
                    );
                    return;
                }
                Some(_) => {}
            }
        }
        let behind = match merge_probe.is_pr_behind_base(&pr_url, &probe).await {
            Ok(behind) => behind,
            Err(err) => {
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    boss_client_grpc::ClientMergeRefusalReason::GithubRefused,
                    merge_error(
                        &work_item_id,
                        Some(&pr_url),
                        "This PR could not be checked for updates; try again.",
                        &err,
                    ),
                );
                return;
            }
        };
        let existing_rebase = work_db.get_ci_merge_rebase(&work_item_id, &pr_url).ok().flatten();
        if !behind {
            // If an earlier Merge click already pushed a rebase onto base, its
            // post-push head wait or arming call may have failed while the
            // branch is now up to date at the rebased head. Skip the rebase and
            // arm directly instead of refusing as up-to-date.
            if let Some(rebase) = existing_rebase
                && let Some(current_head) = probe.head_ref_oid.as_deref().filter(|s| !s.is_empty())
                && rebase.head_sha_before.as_deref() != Some(current_head)
            {
                tracing::info!(
                    %work_item_id,
                    %pr_url,
                    %current_head,
                    base_branch = %rebase.base_branch,
                    "merge_when_ready: PR was already rebased by an earlier click; arming merge on rebased head",
                );
                let after_rebase = AfterRebaseRecord {
                    base_branch: rebase.base_branch,
                    head_sha_before: rebase.head_sha_before,
                    rebased_head_sha: Some(current_head.to_owned()),
                };
                arm_after_ci_rebase(
                    ArmAfterCiRebaseArgs::builder()
                        .server_state(server_state)
                        .work_db(work_db)
                        .sink(sink)
                        .request_id(request_id)
                        .product_id(product_id)
                        .product_name(product_name)
                        .product_slug(product_slug)
                        .work_item_id(work_item_id)
                        .pr_url(pr_url)
                        .mechanism(mechanism)
                        .confirmed_revisions(confirmed_revisions)
                        .maybe_consented_design_plan(consented_design_plan)
                        .pin_caller_head(caller_expected_head_sha.is_some())
                        .publisher(publisher)
                        .build(),
                    after_rebase,
                )
                .await;
                return;
            }
            refuse_merge_when_ready_typed(
                &sink,
                &request_id,
                &work_item_id,
                boss_client_grpc::ClientMergeRefusalReason::ChecksFailing,
                merge_error(
                    &work_item_id,
                    Some(&pr_url),
                    "This PR is up to date but its checks are failing; fix them before merging.",
                    &blocked_reason,
                ),
            );
            return;
        }
        if !mechanical_rebase_enabled {
            refuse_merge_when_ready_typed(
                &sink,
                &request_id,
                &work_item_id,
                boss_client_grpc::ClientMergeRefusalReason::ConflictMaintenanceDisabled,
                "This PR needs an update before merging, and automatic rebasing is disabled; enable automatic rebasing or push an updated branch, then request merge again.".to_owned(),
            );
            return;
        }
        // Guard against double-clicking Merge before GitHub surfaces the head
        // pushed by an already-completed rebase click.
        if let Some(existing) = existing_rebase
            && probe.head_ref_oid.is_some()
            && existing.head_sha_before == probe.head_ref_oid
        {
            if server_state
                .feature_flags
                .is_enabled(boss_feature_flags::CLIENT_MERGE_WHEN_READY_FLAG)
            {
                match work_db.merge_preparation(&work_item_id) {
                    Ok(Some(preparation)) if preparation.failure.is_some() => {
                        refuse_merge_when_ready_typed(
                            &sink,
                            &request_id,
                            &work_item_id,
                            boss_client_grpc::ClientMergeRefusalReason::GithubRefused,
                            "GitHub still reports the previous PR commit; wait for the updated commit to appear, then try merging again.".to_owned(),
                        );
                        return;
                    }
                    Err(err) => {
                        merge_storage_error(
                            &sink,
                            &request_id,
                            &work_item_id,
                            merge_error(
                                &work_item_id,
                                Some(&pr_url),
                                super::review::MERGE_REQUEST_SAVE_FAILED,
                                &err,
                            ),
                        );
                        return;
                    }
                    Ok(_) => {}
                }
            }
            merge_already_requested(
                &sink,
                &request_id,
                work_item_id,
                pr_url,
                merge_when_ready::MergeAction::RebaseWaitingForChecks,
            );
            return;
        }

        // A Trunk intent whose `cancelPullRequest` is still owed cannot be
        // retired by the post-rebase submit, so that submit would be refused
        // after the branch was already force-pushed. Refuse before rebasing.
        if matches!(
            mechanism,
            boss_engine_runtime::merge_mechanism::MergeMechanism::TrunkQueue { .. }
        ) && let Ok(Some(active)) = work_db.get_active_trunk_merge_intent(&work_item_id)
            && matches!(
                active.last_trunk_state.as_deref(),
                Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
                    | Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            )
        {
            super::review::reply_duplicate_trunk_merge_click(&sink, &request_id, work_item_id, pr_url, active);
            return;
        }

        let base_branch = probe
            .base_ref_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("main")
            .to_owned();
        if let Some(busy) =
            boss_engine_runtime::conflict_watch::ci_merge_rebase_busy_reason(&work_db, &work_item_id, &pr_url)
        {
            let reason = busy.log_reason(&base_branch);
            match busy {
                boss_engine_runtime::conflict_watch::CiMergeRebaseBusy::MergeInProgress => {
                    tracing::info!(%work_item_id, %reason, "Merge preparation already in progress");
                    merge_already_requested(
                        &sink,
                        &request_id,
                        work_item_id,
                        pr_url,
                        merge_when_ready::MergeAction::InProgress,
                    );
                }
                // The conflict is already being resolved, so the request only
                // has to be attached to that resolution. Asking for a second
                // click would hand the conflict back to the person.
                boss_engine_runtime::conflict_watch::CiMergeRebaseBusy::UnrelatedConflictResolution
                    if work_db.merge_conflict_engine_owned().unwrap_or(true) =>
                {
                    tracing::info!(%work_item_id, %reason, "Merge request attached to the running conflict resolution");
                    super::review_conflict_merge::handle_known_conflict_merge(
                        &server_state,
                        &work_db,
                        (&sink, &request_id),
                        (&product_id, work_item_id, pr_url),
                        mechanism,
                        (&confirmed_revisions, merge_when_ready::MergeAction::ResolvingConflicts),
                    )
                    .await;
                }
                boss_engine_runtime::conflict_watch::CiMergeRebaseBusy::UnrelatedConflictResolution => {
                    tracing::info!(%work_item_id, %reason, "Merge click refused; unrelated conflict resolution is active");
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        boss_client_grpc::ClientMergeRefusalReason::RepairInProgress,
                        "Boss is resolving conflicts on this PR; click Merge again once it finishes.".to_owned(),
                    );
                }
            }
            return;
        }
        let candidate = boss_work_db::PendingMergeCheck {
            work_item_id: work_item_id.clone(),
            product_id: product_id.clone(),
            pr_url: pr_url.clone(),
        };
        let pr_checker = boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open);
        tracing::info!(
            %work_item_id,
            %pr_url,
            %blocked_reason,
            %base_branch,
            "merge_when_ready: CI-blocked PR is behind base; running mechanical rebase rung",
        );

        // Publish card-visible progress and reply early before the slow
        // lease + rebase + push + head-wait + arm sequence so the app's 60s
        // merge-request timer never expires on a healthy rebase. Later
        // outcomes are surfaced through card state (blocked_detail / Merging
        // transition / conflict handoff).
        let progress_detail = format!("Rebasing onto {base_branch} before merging...");
        if server_state
            .feature_flags
            .is_enabled(boss_feature_flags::CLIENT_MERGE_WHEN_READY_FLAG)
        {
            match work_db.begin_merge_preparation(&work_item_id, &pr_url, &progress_detail) {
                Ok(true) => {}
                Ok(false) => {
                    merge_already_requested(
                        &sink,
                        &request_id,
                        work_item_id,
                        pr_url,
                        merge_when_ready::MergeAction::RebasingOntoBase,
                    );
                    return;
                }
                Err(err) => {
                    merge_storage_error(
                        &sink,
                        &request_id,
                        &work_item_id,
                        merge_error(
                            &work_item_id,
                            Some(&pr_url),
                            super::review::MERGE_REQUEST_SAVE_FAILED,
                            &err,
                        ),
                    );
                    return;
                }
            }
        }
        publish_ci_rebase_progress(
            &work_db,
            publisher.as_ref(),
            &product_id,
            &work_item_id,
            &pr_url,
            &progress_detail,
            "ci_merge_rebase_started",
        )
        .await;
        merge_accepted(
            &sink,
            &request_id,
            work_item_id.clone(),
            pr_url.clone(),
            merge_when_ready::MergeAction::RebasingOntoBase,
        );

        let outcome = boss_engine_runtime::conflict_watch::rebase_for_ci_failure_merge(
            &work_db,
            publisher.as_ref(),
            cube_client.as_ref(),
            &pr_checker,
            &candidate,
            &probe,
            boss_engine_runtime::conflict_watch::CiMergeRebaseRequest {
                blocked_reason: &blocked_reason,
                carry_policy,
            },
        )
        .await;

        use boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome;
        use boss_work_db::MergePreparationFailure;
        let ended = match &outcome {
            CiMergeRebaseOutcome::RebasedAndPushed | CiMergeRebaseOutcome::HandedOffToConflictLadder { .. } => None,
            CiMergeRebaseOutcome::HaltedForSignoff => Some((
                MergePreparationFailure::Signoff,
                "Review and sign off on the flagged deletions before merging.",
            )),
            CiMergeRebaseOutcome::LockfileRegenerationFailed => Some((
                MergePreparationFailure::Conflict,
                "This PR’s lockfile could not be updated automatically; request merge to retry the conflict fix.",
            )),
            CiMergeRebaseOutcome::DeferredForLiveWriter => Some((
                MergePreparationFailure::BaseUpdate,
                "This PR is being updated; wait for the worker to finish before merging.",
            )),
            CiMergeRebaseOutcome::MechanicalRungsUnavailable => Some((
                MergePreparationFailure::BaseUpdate,
                "This PR could not be updated because no workspace was available; try again.",
            )),
            CiMergeRebaseOutcome::WorkspacePreparationFailed => Some((
                MergePreparationFailure::BaseUpdate,
                "This PR could not be updated; try merging again.",
            )),
            CiMergeRebaseOutcome::Busy(_) => Some((
                MergePreparationFailure::BaseUpdate,
                "Another merge preparation is already running; wait for it to finish and try again.",
            )),
            CiMergeRebaseOutcome::Failed(_) => Some((
                MergePreparationFailure::BaseUpdate,
                "This PR could not be updated; check its branch and try again.",
            )),
        };
        if let Some((reason, detail)) = ended {
            if let Err(err) = work_db.fail_merge_preparation(&work_item_id, &pr_url, reason, detail) {
                tracing::error!(%work_item_id, %err, "could not record failed rebase request");
            }
            publisher
                .publish_work_item_changed(&product_id, &work_item_id, "ci_merge_preparation_ended")
                .await;
        }
        match outcome {
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::RebasedAndPushed => {
                // Record the rebase immediately after the push succeeds so a
                // head-wait timeout or post-push arming failure still leaves a
                // durable record for a retry click (and for post-rebase red-CI
                // reporting). `record_after_rebase` updates `rebased_head_sha`
                // once arming succeeds.
                if let Err(err) = work_db.record_ci_merge_rebase(
                    &work_item_id,
                    &pr_url,
                    &base_branch,
                    probe.head_ref_oid.as_deref(),
                    None,
                ) {
                    tracing::warn!(
                        %work_item_id,
                        ?err,
                        "merge_when_ready: failed to record post-rebase tracking after push; continuing",
                    );
                }
                if let Err(err) = work_db.abandon_active_ci_remediations_for_work_item(
                    &work_item_id,
                    "superseded_by_merge_rebase",
                    false,
                ) {
                    tracing::warn!(
                        %work_item_id,
                        ?err,
                        "merge_when_ready: failed to abandon pre-rebase CI remediation attempts; continuing",
                    );
                }
                let rebased_head =
                    match wait_for_rebased_head(merge_probe.as_ref(), &pr_url, probe.head_ref_oid.as_deref()).await {
                        Ok(sha) => sha,
                        Err(message) => {
                            if let Err(err) = work_db.fail_merge_preparation(
                                &work_item_id,
                                &pr_url,
                                MergePreparationFailure::HeadWait,
                                "GitHub has not picked up the updated PR yet; try merging again shortly.",
                            ) {
                                tracing::error!(%work_item_id, %err, "could not record failed head wait");
                            }
                            surface_ci_rebase_card_detail(
                                &work_db,
                                publisher.as_ref(),
                                &product_id,
                                &work_item_id,
                                &pr_url,
                                &merge_error(
                                    &work_item_id,
                                    Some(&pr_url),
                                    "GitHub has not picked up the updated PR yet; try merging again shortly.",
                                    &message,
                                ),
                                "ci_merge_rebase_head_wait_failed",
                            )
                            .await;
                            return;
                        }
                    };
                let after_rebase = AfterRebaseRecord {
                    base_branch: base_branch.clone(),
                    head_sha_before: probe.head_ref_oid.clone(),
                    rebased_head_sha: Some(rebased_head),
                };
                arm_after_ci_rebase(
                    ArmAfterCiRebaseArgs::builder()
                        .server_state(server_state)
                        .work_db(work_db)
                        .sink(sink)
                        .request_id(request_id)
                        .product_id(product_id)
                        .product_name(product_name)
                        .product_slug(product_slug)
                        .work_item_id(work_item_id)
                        .pr_url(pr_url)
                        .mechanism(mechanism)
                        .confirmed_revisions(confirmed_revisions)
                        .maybe_consented_design_plan(consented_design_plan)
                        .pin_caller_head(caller_expected_head_sha.is_some())
                        .publisher(publisher)
                        .reply_already_sent(true)
                        .build(),
                    after_rebase,
                )
                .await;
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::HandedOffToConflictLadder { spawned } => {
                tracing::info!(
                    %work_item_id,
                    %pr_url,
                    spawned,
                    "merge_when_ready: CI-blocked rebase hit conflicts; handed off to conflict ladder",
                );
                match &mechanism {
                    boss_engine_runtime::merge_mechanism::MergeMechanism::Direct => {
                        let started = work_db
                            .start_merge_conflict_resolution(&work_item_id, &pr_url, &base_branch)
                            .unwrap_or(false);
                        if !started {
                            surface_ci_rebase_card_detail(
                                &work_db,
                                publisher.as_ref(),
                                &product_id,
                                &work_item_id,
                                &pr_url,
                                super::review::MERGE_REQUEST_SAVE_FAILED,
                                "ci_merge_conflict_handoff_failed",
                            )
                            .await;
                            return;
                        }
                        if started
                            && let Ok(confirmation) =
                                work_db.remember_confirmed_merge_revisions(&work_item_id, &pr_url, &confirmed_revisions)
                            && !work_db
                                .attach_confirmed_merge_revisions(&work_item_id, &pr_url, &confirmation)
                                .unwrap_or(false)
                        {
                            let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                        }
                    }
                    boss_engine_runtime::merge_mechanism::MergeMechanism::TrunkQueue { target_branch } => {
                        if let Err(message) =
                            ensure_trunk_intent_superseded_by_conflict(&work_db, &work_item_id, &pr_url, target_branch)
                        {
                            let full = format!(
                                "{message}; click Merge again after the conflict is resolved to submit to the Trunk queue"
                            );
                            tracing::warn!(%work_item_id, %pr_url, error = %full, "merge_when_ready: failed to record trunk conflict continuation");
                            surface_ci_rebase_card_detail(&work_db, publisher.as_ref(), &product_id, &work_item_id, &pr_url,
                                "The merge request could not be saved; click Merge again after the conflicts are resolved.",
                                "ci_merge_conflict_handoff_failed").await;
                            return;
                        }
                    }
                }
                if !remember_merge_request(&work_db, &work_item_id, &pr_url, None) {
                    surface_ci_rebase_card_detail(
                        &work_db,
                        publisher.as_ref(),
                        &product_id,
                        &work_item_id,
                        &pr_url,
                        super::review::MERGE_REQUEST_SAVE_FAILED,
                        "ci_merge_conflict_intent_failed",
                    )
                    .await;
                    return;
                }
                publisher
                    .publish_work_item_changed(&product_id, &work_item_id, "merge_conflict_resolution_requested")
                    .await;
                server_state.event_bus.publish(Event::PrReconcileRequested { pr_url });
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::HaltedForSignoff => {
                // Card already moved to `blocked: deletion_signoff` by
                // `rebase_for_ci_failure_merge`, with an outcome-specific
                // `blocked_detail` (flagged deletions + sign-off instruction).
                tracing::info!(
                    %work_item_id,
                    %pr_url,
                    "merge_when_ready: CI-merge rebase halted for deletion sign-off",
                );
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::LockfileRegenerationFailed => {
                // Card already moved to `blocked: merge_conflict` by
                // `rebase_for_ci_failure_merge`. Stamp a fixed recovery
                // sentence onto `blocked_detail` so the card does not keep
                // the in-progress rebase text or leak resolver diagnostics.
                let diagnostic = work_db
                    .list_conflict_resolutions(None, &[], Some(&work_item_id), None)
                    .ok()
                    .into_iter()
                    .flatten()
                    .find_map(|row| {
                        row.failure_reason
                            .filter(|reason| reason.contains("lockfile_regeneration_failed"))
                    })
                    .unwrap_or_else(|| "lockfile regeneration failed with no stored reason".to_owned());
                let detail = merge_error(
                    &work_item_id,
                    Some(&pr_url),
                    "This PR's lockfile could not be updated automatically; request merge to retry the conflict fix.",
                    &diagnostic,
                );
                if work_db
                    .set_blocked_detail(&work_item_id, &pr_url, &detail)
                    .unwrap_or(false)
                {
                    publisher
                        .publish_work_item_changed(&product_id, &work_item_id, "ci_merge_rebase_lockfile_failed")
                        .await;
                }
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::DeferredForLiveWriter => {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    "This PR is being updated; wait for the worker to finish before merging.",
                    "ci_merge_rebase_failed",
                )
                .await;
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::MechanicalRungsUnavailable => {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    "This PR could not be updated because no workspace was available; try again.",
                    "ci_merge_rebase_failed",
                )
                .await;
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::WorkspacePreparationFailed => {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    "This PR could not be updated; try merging again.",
                    "ci_merge_rebase_failed",
                )
                .await;
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::Busy(reason) => {
                // A concurrent click lost the race: the winner owns the
                // card's detail, so leave it untouched.
                tracing::info!(%work_item_id, %pr_url, %reason, "merge_when_ready: CI-merge rebase skipped; another attempt is active");
            }
            boss_engine_runtime::conflict_watch::CiMergeRebaseOutcome::Failed(reason) => {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    &merge_error(
                        &work_item_id,
                        Some(&pr_url),
                        "This PR could not be updated; check its branch and try again.",
                        &reason,
                    ),
                    "ci_merge_rebase_failed",
                )
                .await;
            }
        }
    });
}

/// Wait until GitHub's PR head differs from the pre-rebase SHA. `gh pr view`
/// can lag a cube push; recording the stale SHA would consume the one-shot
/// rebase marker against the old head's red CI.
async fn wait_for_rebased_head(
    merge_probe: &dyn MergeProbe,
    pr_url: &str,
    head_sha_before: Option<&str>,
) -> Result<String, String> {
    let Some(before) = head_sha_before.filter(|s| !s.is_empty()) else {
        let probe = merge_probe
            .probe(pr_url)
            .await
            .map_err(|err| format!("merge_when_ready: rebased, but failed to read the new PR head: {err:#}"))?;
        return probe
            .head_ref_oid
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "merge_when_ready: rebased, but GitHub returned an empty head SHA".to_owned());
    };
    for attempt in 0..REBASED_HEAD_ATTEMPTS {
        match merge_probe.probe(pr_url).await {
            Ok(probe) => {
                if let Some(head) = probe.head_ref_oid.filter(|s| !s.is_empty() && s != before) {
                    return Ok(head);
                }
            }
            Err(err) => {
                tracing::warn!(
                    %pr_url,
                    attempt,
                    ?err,
                    "merge_when_ready: failed to read PR head while waiting for the rebased SHA"
                );
            }
        }
        if attempt + 1 < REBASED_HEAD_ATTEMPTS {
            tokio::time::sleep(REBASED_HEAD_DELAY).await;
        }
    }
    Err("merge_when_ready: rebased onto base, but GitHub still reports the pre-rebase head; try again".to_owned())
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ArmAfterCiRebaseArgs {
    #[builder(default)]
    pin_caller_head: bool,
    server_state: Arc<ServerState>,
    work_db: Arc<WorkDb>,
    sink: Arc<dyn super::review::MergeReplySink>,
    request_id: String,
    product_id: String,
    product_name: String,
    product_slug: String,
    work_item_id: String,
    pr_url: String,
    mechanism: boss_engine_runtime::merge_mechanism::MergeMechanism,
    confirmed_revisions: Vec<boss_protocol::OpenMergeRevision>,
    consented_design_plan: Option<ConsentedDesignPlan>,
    publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
    #[builder(default)]
    reply_already_sent: bool,
}

async fn arm_after_ci_rebase(args: ArmAfterCiRebaseArgs, after_rebase: AfterRebaseRecord) {
    let ArmAfterCiRebaseArgs {
        pin_caller_head,
        server_state,
        work_db,
        sink,
        request_id,
        product_id,
        product_name,
        product_slug,
        work_item_id,
        pr_url,
        mechanism,
        confirmed_revisions,
        consented_design_plan,
        publisher,
        reply_already_sent,
    } = args;
    let rebased_head = after_rebase.rebased_head_sha.as_deref();
    // A rebase that moved the head invalidates the click's consent; an earlier
    // rebase the person has already reviewed leaves it standing for this head.
    let consented = consented_design_plan.filter(|plan| rebased_head == Some(plan.reviewed_head_sha.as_str()));
    let recorded = match consented.as_ref() {
        Some(plan) => work_db.record_design_plan_merge_approval(
            &work_item_id,
            &plan.proposal_id,
            &pr_url,
            &plan.reviewed_head_sha,
            plan.surface,
        ),
        None => Ok(true),
    };
    let allowed = match recorded {
        Ok(true) => work_db.design_plan_merge_signoff_allows_continuation(
            &work_item_id,
            &pr_url,
            rebased_head,
            publisher.feature_flag_enabled("background_coordinator"),
        ),
        refused_or_failed => refused_or_failed,
    };
    match allowed {
        Ok(true) => {}
        Ok(false) => {
            work_db.clear_design_plan_merge_approval_logged(
                &work_item_id,
                "ci rebase changed the approved design plan head",
            );
            let message = "This design PR was updated onto its base branch; review the current plan disclosures and choose Merge again.".to_owned();
            if reply_already_sent {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    &message,
                    "ci_merge_rebase_signoff_required",
                )
                .await;
            } else {
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    boss_client_grpc::ClientMergeRefusalReason::PlanApprovalRequired,
                    message,
                );
            }
            return;
        }
        Err(err) => {
            tracing::warn!(
                %work_item_id,
                %pr_url,
                ?err,
                "merge_when_ready: design plan signoff continuation check failed after CI rebase"
            );
            let message = merge_error(
                &work_item_id,
                Some(&pr_url),
                "This merge request could not be verified after updating the PR; try merging again.",
                &err,
            );
            if reply_already_sent {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    &message,
                    "ci_merge_rebase_signoff_check_failed",
                )
                .await;
            } else {
                merge_storage_error(&sink, &request_id, &work_item_id, message);
            }
            return;
        }
    }
    let pinned_design_plan_head_sha = consented.map(|plan| plan.reviewed_head_sha);
    // The engine's rebase deliberately adopted a new head for this request.
    // Keep phone queue submissions pinned to that verified head, rather than
    // treating a repair as permission to submit any later external push.
    let caller_head = if pin_caller_head {
        after_rebase.rebased_head_sha.clone()
    } else {
        None
    };
    match mechanism {
        boss_engine_runtime::merge_mechanism::MergeMechanism::Direct => {
            arm_direct_github_merge(
                DirectMergeArmRequest::builder()
                    .work_db(work_db)
                    .sink(sink)
                    .request_id(request_id)
                    .product_id(product_id)
                    .product_name(product_name)
                    .product_slug(product_slug)
                    .work_item_id(work_item_id)
                    .pr_url(pr_url)
                    .confirmed_revisions(confirmed_revisions)
                    .publisher(publisher)
                    .event_bus(server_state.event_bus.clone())
                    .direct_merge_executor(server_state.direct_merge_executor.clone())
                    .publish_reason("ci_merge_rebase_armed")
                    .always_publish(true)
                    .release_deferred_conflict_on_refusal(false)
                    .kick_reconciler_on_error(true)
                    .maybe_pinned_design_plan_head_sha(pinned_design_plan_head_sha)
                    .after_rebase(after_rebase)
                    .reply_already_sent(reply_already_sent)
                    .build(),
            )
            .await;
        }
        boss_engine_runtime::merge_mechanism::MergeMechanism::TrunkQueue { target_branch } => {
            handle_trunk_queue_merge(
                server_state.clone(),
                work_db,
                sink,
                request_id,
                TrunkQueueMergeRequest::builder()
                    .product_id(product_id)
                    .work_item_id(work_item_id)
                    .pr_url(pr_url)
                    .target_branch(target_branch)
                    .retire_stale_and_retry(true)
                    .kick_pr_reconciler(true)
                    .publish_reason("ci_merge_rebase_trunk_submitted")
                    .maybe_caller_expected_head_sha(caller_head)
                    .maybe_pinned_design_plan_head_sha(pinned_design_plan_head_sha)
                    .after_rebase(after_rebase)
                    .reply_already_sent(reply_already_sent)
                    .build(),
            )
            .await;
        }
    }
}

/// Create (or stamp) an active Trunk intent in `boss:superseded_by_conflict`
/// so the existing cancel/resubmit path submits after the conflict fix lands.
#[derive(Debug)]
pub(super) enum TrunkConflictIntentError {
    InvalidPr(String),
    OtherActivePr(String),
    Storage(String),
}

impl std::fmt::Display for TrunkConflictIntentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPr(message) | Self::Storage(message) => f.write_str(message),
            Self::OtherActivePr(url) => write!(f, "merge_when_ready: a trunk merge intent is already active for {url}"),
        }
    }
}

pub(super) fn ensure_trunk_intent_superseded_by_conflict(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    target_branch: &str,
) -> Result<(), TrunkConflictIntentError> {
    let coords = boss_engine_merge_poller::trunk_merge::parse_trunk_pr_coordinates(pr_url)
        .map_err(|err| TrunkConflictIntentError::InvalidPr(format!("merge_when_ready: {err}")))?;
    let sentinel = boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT;
    let insert_input = boss_work_db::TrunkMergeIntentInsertInput::builder()
        .work_item_id(work_item_id)
        .pr_url(pr_url)
        .pr_number(coords.number as i64)
        .repo(format!("{}/{}", coords.owner, coords.repo))
        .target_branch(target_branch)
        .initial_trunk_state(sentinel)
        .build();
    match work_db.insert_trunk_merge_intent(insert_input) {
        Ok(Some(_intent)) => Ok(()),
        Ok(None) => {
            let active = work_db
                .get_active_trunk_merge_intent(work_item_id)
                .map_err(|err| {
                    TrunkConflictIntentError::Storage(format!(
                        "merge_when_ready: failed to load active trunk merge intent: {err}"
                    ))
                })?
                .ok_or_else(|| {
                    TrunkConflictIntentError::Storage(
                        "merge_when_ready: could not record a trunk merge intent for conflict continuation".to_owned(),
                    )
                })?;
            if active.pr_url != pr_url {
                return Err(TrunkConflictIntentError::OtherActivePr(active.pr_url));
            }
            // A review hold already owns the cancel and the resubmit, and
            // settling it waits for the conflict to be resolved too.
            if boss_engine_merge_poller::trunk_merge::is_trunk_intent_held_for_review(
                active.last_trunk_state.as_deref(),
            ) {
                return Ok(());
            }
            if boss_engine_merge_poller::trunk_merge::intent_is_live_in_queue(active.last_trunk_state.as_deref()) {
                boss_engine_merge_poller::trunk_merge::mark_trunk_intent_superseded_by_conflict(work_db, work_item_id);
            } else {
                // Non-live active intents (most commonly `'failed'` /
                // `'pending_failure'` left by a Trunk eviction) are ignored by
                // `mark_trunk_intent_superseded_by_conflict` so a mid-queue
                // conflict sweep cannot clobber an eviction episode. Here the
                // human explicitly clicked Merge and the rebase handed off to
                // the conflict ladder, so conflict retirement owns the resubmit
                // continuation and must see `boss:superseded_by_conflict`.
                work_db
                    .record_trunk_merge_intent_state(&active.id, sentinel)
                    .map_err(|err| {
                        TrunkConflictIntentError::Storage(format!(
                            "merge_when_ready: could not mark trunk merge intent superseded-by-conflict: {err}"
                        ))
                    })?;
            }
            let confirmed = work_db
                .get_active_trunk_merge_intent(work_item_id)
                .ok()
                .flatten()
                .is_some_and(|intent| intent.last_trunk_state.as_deref() == Some(sentinel));
            if !confirmed {
                return Err(TrunkConflictIntentError::Storage(
                    "merge_when_ready: could not mark trunk merge intent superseded-by-conflict for continuation"
                        .to_owned(),
                ));
            }
            Ok(())
        }
        Err(err) => Err(TrunkConflictIntentError::Storage(format!(
            "merge_when_ready: failed to record trunk merge intent: {err}"
        ))),
    }
}

#[cfg(test)]
#[path = "review_ci_rebase_tests.rs"]
mod tests;
