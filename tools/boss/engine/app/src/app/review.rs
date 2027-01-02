//! `FrontendRequest` handlers — merge-when-ready and review terminals.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

use super::review_ci_rebase::surface_ci_rebase_card_detail;
use super::review_conflict_merge::{
    ConflictEvidence, TrunkRefusalProbe, handle_blocked_conflict_merge, handle_known_conflict_merge,
    is_parked_for_conflict, refusal_conflict_probe, refusal_may_be_mergeability, resume_trunk_conflict_resolution,
    start_conflict_resolution_for_merge,
};
use super::*;
use boss_client_grpc::ClientMergeRefusalReason;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;

mod phone_answer;
mod phone_merge;
mod reply;
pub(super) use reply::MergeReplySink;
mod waiting;

pub(crate) use boss_merge_request::PhoneMergeIdempotencyStore;
#[cfg(test)]
pub(crate) use phone_answer::{PHONE_ANSWER_INNER_SPAWN, PHONE_ANSWER_TEST_HOOKS, PhoneAnswerTestHooks};
pub(crate) use phone_answer::{execute_phone_answer_owner_question, overlay_answer_confirmations};
pub(crate) use phone_merge::execute_phone_merge_when_ready;

/// Shown when a merge request could not be recorded, including when a
/// conflict handoff could not start.
pub(super) const MERGE_REQUEST_SAVE_FAILED: &str = "This PR’s merge request could not be saved; try merging again.";
pub(super) use boss_merge_request::AUTO_PR_MAINTENANCE_DISABLED_MESSAGE as AUTO_PR_MAINTENANCE_DISABLED_FOR_CONFLICT;

/// Keep diagnostic context in the engine log, never in a Merge banner.
pub(super) fn merge_error(
    work_item_id: &str,
    pr_url: Option<&str>,
    message: &str,
    diagnostic: impl std::fmt::Display,
) -> String {
    tracing::warn!(%work_item_id, pr_url, %diagnostic, "Merge request could not be completed");
    message.to_owned()
}

#[cfg(test)]
pub(crate) fn assert_plain_merge_message(message: &str) {
    for token in [
        "last_trunk_state=",
        "merge_when_ready:",
        "boss:",
        "https://",
        "intent_id",
        "head_sha",
    ] {
        assert!(!message.contains(token), "{message}");
    }
}

pub(super) fn merge_accepted(
    sink: &dyn MergeReplySink,
    request_id: &str,
    work_item_id: String,
    pr_url: String,
    action: merge_when_ready::MergeAction,
) {
    sink.reply(
        request_id,
        phone_merge::SharedMergeOutcome::Accepted {
            work_item_id,
            pr_url,
            action: action.as_str().to_owned(),
            detail: phone_merge::action_detail(&action).to_owned(),
        },
    );
}

pub(super) fn merge_already_requested(
    sink: &dyn MergeReplySink,
    request_id: &str,
    work_item_id: String,
    pr_url: String,
    action: merge_when_ready::MergeAction,
) {
    sink.reply(
        request_id,
        phone_merge::SharedMergeOutcome::AlreadyRequested {
            work_item_id,
            pr_url,
            action: action.as_str().to_owned(),
            detail: phone_merge::action_detail(&action).to_owned(),
        },
    );
}

pub(super) fn merge_already_merged(sink: &dyn MergeReplySink, request_id: &str, work_item_id: String, pr_url: String) {
    let action = merge_when_ready::MergeAction::AlreadyMerged;
    sink.reply(
        request_id,
        phone_merge::SharedMergeOutcome::AlreadyMerged {
            work_item_id,
            pr_url,
            action: action.as_str().to_owned(),
            detail: phone_merge::action_detail(&action).to_owned(),
        },
    );
}

pub(super) fn merge_confirmation_required(
    sink: &dyn MergeReplySink,
    request_id: &str,
    work_item_id: String,
    revisions: Vec<boss_protocol::OpenMergeRevision>,
) {
    sink.reply(
        request_id,
        phone_merge::SharedMergeOutcome::ConfirmationRequired {
            work_item_id,
            revisions,
        },
    );
}

pub(super) fn merge_storage_error(sink: &dyn MergeReplySink, request_id: &str, work_item_id: &str, message: String) {
    tracing::warn!(
        %work_item_id,
        reason = %message,
        outcome = "error",
        "merge_when_ready: storage error",
    );
    sink.reply(
        request_id,
        phone_merge::SharedMergeOutcome::StorageError {
            message: message.clone(),
        },
    );
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct MergeExecutionInput {
    pub server_state: Arc<ServerState>,
    pub work_db: Arc<WorkDb>,
    pub sink: Arc<dyn MergeReplySink>,
    pub request_id: String,
    pub recv_instant: std::time::Instant,
    pub work_item_id: String,
    #[builder(default)]
    pub confirmed_revisions: Vec<boss_protocol::OpenMergeRevision>,
    pub design_plan_consent: Option<boss_protocol::DesignPlanMergeConsent>,
    pub expected_head_sha: Option<String>,
    pub actor: &'static str,
    pub surface: &'static str,
    pub basis: String,
    pub is_deliberate_human_caller: bool,
}

/// Handle the owner's Merge press.
///
/// This path is an intentional owner override of the AI review gate: it does
/// not require a completed AI review of the current head before submitting
/// the merge. That is a human decision about the head as it stands, not the
/// engine re-authorizing a standing request. Automatic continuation of a
/// standing request is separate (`merge_intent::review_section_allows_settle`)
/// and still holds the merge until the current head's AI review clears.
/// Keep this distinction documented in `tools/boss/docs/merge-intent.md`.
pub(super) async fn handle_merge_when_ready(ctx: Dispatch, req: boss_protocol::rpc::MergeWhenReady) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        recv_instant,
        peer_pid,
        session_id,
        ..
    } = ctx;
    let boss_protocol::rpc::MergeWhenReady {
        work_item_id,
        confirmed_revisions,
        design_plan_consent,
    } = req;
    let basis = resolve_write_basis(
        &server_state,
        peer_pid,
        &session_id,
        &request_id,
        "handle_merge_when_ready",
    )
    .await;
    let surface =
        if transport_default_created_via(&server_state, &session_id).await == boss_protocol::CREATED_VIA_MAC_APP {
            "app_button"
        } else {
            "cli_or_socket"
        };
    tracing::info!(%request_id, %work_item_id, elapsed_ms = recv_instant.elapsed().as_secs_f64() * 1000.0, "merge request handler entered");
    let work_item_id = match server_state.resolve_work_item_id(&work_item_id).await {
        Ok(id) => id,
        Err(err) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: merge_error(
                        &work_item_id,
                        None,
                        "This card could not be loaded; refresh the board and try again.",
                        &err,
                    ),
                },
            );
            return;
        }
    };
    let actor = resolve_status_actor(&server_state, peer_pid);
    let is_deliberate_human_caller = matches!(server_state.classify_peer(peer_pid), PeerClass::Other)
        && actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN;
    execute_merge_when_ready(
        MergeExecutionInput::builder()
            .server_state(server_state)
            .work_db(work_db)
            .sink(sink)
            .request_id(request_id)
            .recv_instant(recv_instant)
            .work_item_id(work_item_id)
            .confirmed_revisions(confirmed_revisions)
            .maybe_design_plan_consent(design_plan_consent)
            .actor(actor)
            .surface(surface)
            .basis(basis)
            .is_deliberate_human_caller(is_deliberate_human_caller)
            .build(),
    )
    .await;
}

/// Shared Merge When Ready execution path called by both the Mac frontend
/// request handler and the phone `BoardService.MergeWhenReady` RPC.
pub(super) async fn execute_merge_when_ready(input: MergeExecutionInput) {
    let MergeExecutionInput {
        server_state,
        work_db,
        sink,
        request_id,
        recv_instant,
        work_item_id,
        confirmed_revisions,
        design_plan_consent,
        expected_head_sha,
        actor,
        surface,
        basis,
        is_deliberate_human_caller,
    } = input;
    let work_item_id = match work_db.resolve_task_chain_root(&work_item_id) {
        Ok(Some(root_id)) => root_id,
        Ok(None) | Err(_) => work_item_id,
    };
    {
        if let Err(err) = work_db.record_merge_observation(
            &work_item_id,
            MergeLedgerEvent::Requested,
            "merge_when_ready",
            (actor, surface, &basis),
        ) {
            tracing::warn!(?err, %work_item_id, "could not record merge request observation");
        }
        // Pre-flight: task must exist and be a Task/Chore. Read the persisted
        // status: the board projection shows a card with a standing request
        // as in review, which would skip the routing and refusals below.
        let item = match work_db.get_work_item_for_merge_readiness(&work_item_id) {
            Ok(item) => item,
            Err(err) => {
                merge_storage_error(
                    &sink,
                    &request_id,
                    &work_item_id,
                    merge_error(
                        &work_item_id,
                        None,
                        "This card could not be loaded; refresh the board and try again.",
                        &err,
                    ),
                );
                return;
            }
        };
        let (pr_url, task_status, blocked_reason, product_id, pr_mergeable_state, ai_review_state) = match &item {
            WorkItem::Task(task) | WorkItem::Chore(task) => (
                task.pr_url.clone(),
                task.status.clone(),
                task.blocked_reason.clone(),
                task.product_id.clone(),
                task.pr_mergeable_state.clone(),
                task.ai_review_state.clone(),
            ),
            _ => {
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    ClientMergeRefusalReason::NotInReview,
                    "Merge is only available for tasks and chores.".to_owned(),
                );
                return;
            }
        };
        if let Some(url) = pr_url.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && work_db.is_work_item_pr_merged(&work_item_id, url).unwrap_or(false)
        {
            merge_already_merged(&sink, &request_id, work_item_id, url.to_owned());
            return;
        }
        let task = match &item {
            WorkItem::Task(task) | WorkItem::Chore(task) => task,
            _ => unreachable!(),
        };
        let use_shared_gates = expected_head_sha.is_some()
            || server_state
                .feature_flags
                .is_enabled(boss_feature_flags::MAC_SHARED_MERGE_GATES_FLAG);
        let facts = if use_shared_gates {
            match work_db.load_board_merge_facts(&product_id, std::slice::from_ref(&work_item_id)) {
                Ok(facts) => facts,
                Err(err) => {
                    merge_storage_error(
                        &sink,
                        &request_id,
                        &work_item_id,
                        merge_error(&work_item_id, pr_url.as_deref(), MERGE_REQUEST_SAVE_FAILED, &err),
                    );
                    return;
                }
            }
        } else {
            let merge_mechanism = match work_db.get_product(&product_id) {
                Ok(product) => product.and_then(|p| p.merge_mechanism),
                Err(err) => {
                    merge_storage_error(
                        &sink,
                        &request_id,
                        &work_item_id,
                        merge_error(
                            &work_item_id,
                            pr_url.as_deref(),
                            "The product for this PR could not be loaded; try again.",
                            &err,
                        ),
                    );
                    return;
                }
            };
            let auto_pr_maintenance_enabled = work_db.product_auto_pr_maintenance_enabled(&product_id).unwrap_or(true);
            let revisions = match work_db.open_merge_revisions(&work_item_id) {
                Ok(revisions) => revisions,
                Err(err) => {
                    merge_storage_error(
                        &sink,
                        &request_id,
                        &work_item_id,
                        merge_error(&work_item_id, pr_url.as_deref(), MERGE_REQUEST_SAVE_FAILED, &err),
                    );
                    return;
                }
            };
            let mut open_revisions = std::collections::HashMap::new();
            open_revisions.insert(work_item_id.clone(), revisions);
            let mut retry_conflict_revisions = std::collections::HashMap::new();
            if let Ok(Some(revision)) =
                super::review_conflict_merge::parked_conflict_revision_to_retry(&work_db, &work_item_id)
            {
                retry_conflict_revisions.insert(work_item_id.clone(), revision);
            }
            boss_work_db::BoardMergeFacts::builder()
                .open_revisions(open_revisions)
                .retry_conflict_revisions(retry_conflict_revisions)
                .auto_pr_maintenance_enabled(auto_pr_maintenance_enabled)
                .maybe_merge_mechanism(merge_mechanism)
                .build()
        };
        let mechanism = match boss_merge_request::evaluate_merge_gates(
            task,
            &boss_merge_request::MergeGateFacts {
                merge_mechanism: facts.merge_mechanism.as_deref(),
                auto_pr_maintenance_enabled: facts.auto_pr_maintenance_enabled,
                open_revisions: facts.open_revisions.get(&task.id).map(Vec::as_slice),
                retry_conflict_revision: facts.retry_conflict_revisions.get(&task.id).map(String::as_str),
                queue: if !use_shared_gates {
                    boss_merge_request::QueueGate::Clear
                } else if facts.mismatched_trunk_pr_roots.contains(&task.id) {
                    boss_merge_request::QueueGate::OtherPullRequest
                } else if facts.withdrawing_trunk_roots.contains(&task.id) {
                    boss_merge_request::QueueGate::Withdrawing
                } else {
                    boss_merge_request::QueueGate::Clear
                },
            },
            facts.pr_head_shas.get(&work_item_id).map(String::as_str),
            expected_head_sha.is_some(),
            use_shared_gates,
            &confirmed_revisions,
        ) {
            Ok(mechanism) => mechanism,
            Err((ClientMergeRefusalReason::OpenRevisions, _)) => {
                let retry = facts
                    .retry_conflict_revisions
                    .get(&work_item_id)
                    .filter(|_| boss_merge_request::has_known_merge_conflict(task));
                let revisions = facts
                    .open_revisions
                    .get(&work_item_id)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|revision| Some(&revision.id) != retry)
                    .collect();
                if let Err(err) = work_db.record_merge_observation(
                    &work_item_id,
                    MergeLedgerEvent::ConfirmationRequired,
                    "open_revisions",
                    (
                        "engine",
                        "engine_internal",
                        "handle_merge_when_ready:open_merge_revisions",
                    ),
                ) {
                    tracing::warn!(?err, %work_item_id, "could not record merge confirmation observation");
                }
                merge_confirmation_required(&sink, &request_id, work_item_id, revisions);
                return;
            }
            Err((reason, message)) => {
                refuse_merge_when_ready_typed(&sink, &request_id, &work_item_id, reason, message);
                return;
            }
        };
        match work_db.check_left_out_work_before_merge(&work_item_id) {
            Ok(state) => {
                if let Some(message) = state.refusal_message() {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::OpenQuestion,
                        message.to_owned(),
                    );
                    return;
                }
            }
            Err(err) => {
                merge_storage_error(
                    &sink,
                    &request_id,
                    &work_item_id,
                    merge_error(
                        &work_item_id,
                        pr_url.as_deref(),
                        "Left-out work could not be checked; try again.",
                        &err,
                    ),
                );
                return;
            }
        }
        let is_conflict_blocked = task_status == TaskStatus::Blocked
            && blocked_reason.as_deref() == Some("merge_conflict")
            && pr_mergeable_state.as_deref() != Some("mergeable");
        let ci_blocked_reason = if is_conflict_blocked {
            None
        } else if task_status == TaskStatus::InReview {
            // A previous Merge click may have rebased the PR and pushed, then
            // failed to arm (head-wait timeout, arming error). The pushed rebase
            // abandons the CI remediations, so the next in-flight CI poll can
            // move the card back to review. Keep routing such a click through
            // the verified-head arming path until arming records the rebased
            // head or a terminal outcome consumes the record.
            pr_url
                .as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|url| work_db.get_ci_merge_rebase(&work_item_id, url).ok().flatten())
                .filter(|rebase| rebase.rebased_head_sha.is_none() && rebase.head_sha_before.is_some())
                .map(|_| "ci_failure".to_owned())
        } else if task_status == TaskStatus::Blocked
            && matches!(blocked_reason.as_deref(), Some("ci_failure" | "ci_failure_exhausted"))
        {
            blocked_reason
        } else {
            None
        };
        let pr_url = task.pr_url.as_deref().unwrap_or_default().trim().to_owned();
        let is_known_conflict = task_status == TaskStatus::InReview
            && ci_blocked_reason.is_none()
            && pr_mergeable_state.as_deref() == Some("conflicting");
        if server_state.is_github_traffic_paused() {
            refuse_merge_when_ready_typed(
                &sink,
                &request_id,
                &work_item_id,
                ClientMergeRefusalReason::GithubRefused,
                merge_when_ready::GITHUB_PAUSED_MERGE_MESSAGE.to_owned(),
            );
            return;
        }
        // When a merge press retries a parked conflict-fix revision, exclude
        // that very revision from the "Merge anyway?" confirmation prompt so
        // the owner is not asked to confirm merging past the fix being re-run.
        let retry_conflict_revision_id = if is_conflict_blocked || is_known_conflict {
            super::review_conflict_merge::parked_conflict_revision_to_retry(&work_db, &work_item_id)
                .ok()
                .flatten()
        } else {
            None
        };
        let observed_pr_head_sha = work_db
            .get_pr_status_snapshot(&work_item_id)
            .ok()
            .flatten()
            .and_then(|s| s.head_sha)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        // Only the phone coalesces repeat presses; Mac presses must reach the
        // executor again so they can re-arm auto-merge disabled on GitHub.
        let has_repeat_safe_active_request = expected_head_sha.as_ref().is_some_and(|expected| {
            !is_conflict_blocked
                && !is_known_conflict
                && (work_db
                    .get_active_github_merge_intent(&work_item_id, &pr_url)
                    .ok()
                    .flatten()
                    .is_some_and(|intent| intent.head_sha == *expected)
                    || work_db
                        .active_merge_intent(&work_item_id, &pr_url)
                        .ok()
                        .flatten()
                        .is_some_and(|intent| {
                            intent.reason.as_deref() != Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
                                && (intent.approved_head_sha.as_ref() == Some(expected)
                                    || (intent.decided_head_sha.as_ref() == Some(expected)
                                        && (intent.automatic_merges > 0
                                            || work_db.merge_intent_repaired_head(&intent, expected).unwrap_or(false))))
                        }))
        });
        if let Some(ref expected_head) = expected_head_sha {
            match observed_pr_head_sha.as_deref() {
                None => {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::HeadUnknown,
                        "Boss has not observed this pull request’s current commit yet; wait a moment and try again."
                            .to_owned(),
                    );
                    return;
                }
                Some(current_head) if current_head != expected_head.as_str() => {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::HeadChanged,
                        "This pull request changed since you opened it; review the latest commit and try again."
                            .to_owned(),
                    );
                    return;
                }
                Some(_) => {}
            }
        }
        let bg_coordinator_enabled = server_state.feature_flags.is_enabled("background_coordinator");
        let design_plan_preflight = match work_db.preflight_design_plan_merge_signoff(
            &work_item_id,
            &pr_url,
            is_deliberate_human_caller,
            bg_coordinator_enabled,
        ) {
            Ok(boss_work_db::project_plans::DesignPlanMergePreflight::Refused(reason)) => {
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    ClientMergeRefusalReason::PlanApprovalRequired,
                    reason,
                );
                return;
            }
            Ok(preflight) => preflight,
            Err(err) => {
                merge_storage_error(
                    &sink,
                    &request_id,
                    &work_item_id,
                    merge_error(
                        &work_item_id,
                        Some(&pr_url),
                        "This design’s implementation plan could not be verified; try merging again.",
                        &err,
                    ),
                );
                return;
            }
        };
        if let boss_work_db::project_plans::DesignPlanMergePreflight::RequiresPinnedApproval {
            proposal_id,
            reviewed_head_sha,
        } = &design_plan_preflight
        {
            match design_plan_consent.as_ref() {
                None => {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::PlanApprovalRequired,
                        "This merge request is missing the plan disclosures you reviewed; refresh Review and merge again."
                            .to_owned(),
                    );
                    return;
                }
                Some(consent)
                    if consent.proposal_id != *proposal_id
                        || consent.reviewed_head_sha != *reviewed_head_sha
                        || !boss_github::pr_url::same_pr(&consent.pr_url, &pr_url) =>
                {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::PlanApprovalRequired,
                        "This merge request no longer matches the plan disclosures you reviewed; refresh Review and merge again."
                            .to_owned(),
                    );
                    return;
                }
                Some(_) => {}
            }
        }
        // The open revisions the person confirmed with this request. They are
        // stored with the request only once it is about to reach GitHub, so
        // every refusal before that point leaves nothing behind.
        let confirmed_now: Vec<_> = facts
            .open_revisions
            .get(&work_item_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|revision| Some(&revision.id) != retry_conflict_revision_id.as_ref())
            .collect();
        let product = match work_db.get_product(&product_id) {
            Ok(Some(product)) => product,
            Ok(None) => {
                merge_storage_error(
                    &sink,
                    &request_id,
                    &work_item_id,
                    merge_error(
                        &work_item_id,
                        Some(&pr_url),
                        "The product for this PR could not be loaded; refresh the board and try again.",
                        &product_id,
                    ),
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
                        "The product for this PR could not be loaded; try again.",
                        &err,
                    ),
                );
                return;
            }
        };
        if (is_conflict_blocked || is_known_conflict)
            && matches!(
                &mechanism,
                boss_engine_runtime::merge_mechanism::MergeMechanism::TrunkQueue { .. }
            )
            && let Some(expected) = expected_head_sha.as_deref()
            && let Err((reason, message)) = verify_trunk_caller_head(&server_state, &pr_url, expected).await
        {
            refuse_merge_when_ready_typed(&sink, &request_id, &work_item_id, reason, message);
            return;
        }
        if is_conflict_blocked {
            handle_blocked_conflict_merge(
                &server_state,
                &work_db,
                &sink,
                &request_id,
                (&product_id, work_item_id, pr_url),
                mechanism,
                &confirmed_now,
            )
            .await;
            return;
        }
        if task_status == TaskStatus::InReview
            && ci_blocked_reason.is_none()
            && pr_mergeable_state.as_deref() == Some("conflicting")
        {
            handle_known_conflict_merge(
                &server_state,
                &work_db,
                (&sink, &request_id),
                (&product_id, work_item_id, pr_url),
                mechanism,
                (&confirmed_now, merge_when_ready::MergeAction::ResolvingConflicts),
            )
            .await;
            return;
        }
        if let Some(ci_blocked_reason) = ci_blocked_reason {
            super::review_ci_rebase::handle_ci_failure_merge_rebase(
                super::review_ci_rebase::CiFailureMergeRebaseContext {
                    server_state,
                    work_db,
                    sink,
                    request_id,
                    product_id,
                    product_name: product.name,
                    product_slug: product.slug,
                    work_item_id,
                    pr_url,
                    blocked_reason: ci_blocked_reason,
                    mechanism,
                    confirmed_revisions: confirmed_now,
                    consented_design_plan: match design_plan_preflight {
                        boss_work_db::project_plans::DesignPlanMergePreflight::RequiresPinnedApproval {
                            proposal_id,
                            reviewed_head_sha,
                        } => Some(super::review_ci_rebase::ConsentedDesignPlan {
                            proposal_id,
                            reviewed_head_sha,
                            surface,
                        }),
                        _ => None,
                    },
                    caller_expected_head_sha: expected_head_sha,
                },
            )
            .await;
            return;
        }
        if matches!(mechanism, boss_engine_runtime::merge_mechanism::MergeMechanism::Direct)
            && has_repeat_safe_active_request
        {
            merge_already_requested(
                &sink,
                &request_id,
                work_item_id,
                pr_url,
                merge_when_ready::MergeAction::RequestRecorded,
            );
            return;
        }
        // A press is the owner's explicit decision about the head as it
        // stands, so it may bypass the AI review gate that automatic
        // continuation of a standing request must honour. Leave an audit
        // trail of that override whenever the pressed head has no completed
        // current review; the behaviour itself is intentional, not a gap.
        let ai_review_unfinished = matches!(
            ai_review_state.as_deref(),
            Some(
                boss_work_db::AI_REVIEW_STATE_NOT_REVIEWED
                    | boss_work_db::AI_REVIEW_STATE_REVIEW_QUEUED
                    | boss_work_db::AI_REVIEW_STATE_REVIEWING
            )
        );
        if ai_review_unfinished {
            tracing::info!(
                %work_item_id,
                %pr_url,
                ai_review_state = ?ai_review_state,
                "merge press: owner explicitly overrides the current head's unfinished AI review",
            );
            if let Err(err) = work_db.record_merge_observation(
                &work_item_id,
                MergeLedgerEvent::OwnerOverride,
                "ai_review_not_current",
                (actor, surface, &basis),
            ) {
                tracing::warn!(?err, %work_item_id, "could not record merge AI-review override observation");
            }
        }
        let pinned_design_plan_head_sha = match design_plan_preflight {
            boss_work_db::project_plans::DesignPlanMergePreflight::NotRequired => None,
            boss_work_db::project_plans::DesignPlanMergePreflight::RequiresPinnedApproval {
                proposal_id,
                reviewed_head_sha,
            } => {
                match work_db.record_design_plan_merge_approval(
                    &work_item_id,
                    &proposal_id,
                    &pr_url,
                    &reviewed_head_sha,
                    surface,
                ) {
                    Ok(true) => Some(reviewed_head_sha),
                    Ok(false) => {
                        refuse_merge_when_ready_typed(
                            &sink,
                            &request_id,
                            &work_item_id,
                            ClientMergeRefusalReason::PlanApprovalRequired,
                            "This design PR changed since its plan disclosures were reviewed; wait for plan review on the current commit before merging."
                                .to_owned(),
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
                                "This merge request could not be saved; try again.",
                                &err,
                            ),
                        );
                        return;
                    }
                }
            }
            boss_work_db::project_plans::DesignPlanMergePreflight::Refused(_) => unreachable!(),
        };
        match mechanism {
            boss_engine_runtime::merge_mechanism::MergeMechanism::Direct => {
                tracing::info!(%request_id, elapsed_ms = recv_instant.elapsed().as_secs_f64() * 1000.0, "merge request preflight completed");
                let arm = DirectMergeArmRequest::builder()
                    .work_db(work_db)
                    .sink(sink)
                    .request_id(request_id)
                    .product_id(product_id)
                    .product_name(product.name)
                    .product_slug(product.slug)
                    .work_item_id(work_item_id)
                    .pr_url(pr_url)
                    .confirmed_revisions(confirmed_now)
                    .publisher(server_state.publisher.clone())
                    .event_bus(server_state.event_bus.clone())
                    .direct_merge_executor(server_state.direct_merge_executor.clone())
                    .maybe_merge_priority_labels(server_state.sweep_host.merge_priority_labels())
                    .feature_flags(server_state.feature_flags.clone())
                    .publish_reason("gh_merge_queue_submitted")
                    .always_publish(false)
                    .release_deferred_conflict_on_refusal(true)
                    .kick_reconciler_on_error(false)
                    .maybe_pinned_design_plan_head_sha(pinned_design_plan_head_sha)
                    .maybe_caller_expected_head_sha(expected_head_sha)
                    .recv_instant(recv_instant)
                    .build();
                // Spawn the GitHub interaction so the main loop isn't blocked.
                boss_task_scope::spawn(async move {
                    arm_direct_github_merge(arm).await;
                });
            }
            boss_engine_runtime::merge_mechanism::MergeMechanism::TrunkQueue { target_branch } => {
                handle_trunk_queue_merge(
                    server_state,
                    work_db,
                    sink,
                    request_id,
                    TrunkQueueMergeRequest::builder()
                        .product_id(product_id)
                        .work_item_id(work_item_id)
                        .pr_url(pr_url)
                        .target_branch(target_branch)
                        .retire_stale_and_retry(false)
                        .kick_pr_reconciler(false)
                        .publish_reason("trunk_merge_submitted")
                        .maybe_pinned_design_plan_head_sha(pinned_design_plan_head_sha)
                        .maybe_caller_expected_head_sha(expected_head_sha)
                        .build(),
                )
                .await;
            }
        }
    }
}

/// Record the person's merge request so it stands through a failed merge
/// attempt and the automatic fix that follows (`WorkDb::record_merge_intent`).
/// Returns whether it was recorded. The submission it belongs to has already
/// been accepted, so a failed write is logged rather than surfaced: with no
/// recorded request, a failed attempt returns the item to Review with no
/// merge-request explanation on the card.
pub(super) fn remember_merge_request(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    approved_head_sha: Option<&str>,
) -> bool {
    match work_db.record_merge_intent(work_item_id, pr_url, approved_head_sha) {
        Ok(_) => {
            if let Err(err) = work_db.finish_merge_preparation(work_item_id, pr_url) {
                tracing::warn!(%work_item_id, %err, "could not finish merge preparation");
            }
            true
        }
        Err(err) => {
            tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not record the standing merge request");
            false
        }
    }
}

/// Shared Direct-path arming used by both the in-review Merge click and the
/// post-CI-rebase path.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct DirectMergeArmRequest {
    pub work_db: Arc<WorkDb>,
    pub sink: Arc<dyn MergeReplySink>,
    pub request_id: String,
    pub product_id: String,
    pub product_name: String,
    pub product_slug: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub confirmed_revisions: Vec<boss_protocol::OpenMergeRevision>,
    pub publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
    pub event_bus: Arc<EventBus>,
    pub direct_merge_executor: Arc<dyn merge_when_ready::DirectMergeExecutor>,
    pub merge_priority_labels: Option<Arc<dyn boss_engine_merge_priority_label::MergePriorityLabelApi>>,
    pub feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    pub publish_reason: &'static str,
    pub always_publish: bool,
    pub release_deferred_conflict_on_refusal: bool,
    pub kick_reconciler_on_error: bool,
    pub after_rebase: Option<AfterRebaseRecord>,
    pub pinned_design_plan_head_sha: Option<String>,
    pub caller_expected_head_sha: Option<String>,
    pub recv_instant: Option<std::time::Instant>,
    /// True when an early `MergeWhenReadyAccepted { action: "rebasing_onto_base" }`
    /// was already sent to the caller before the rebase started. When set, no
    /// second reply is sent on `request_id`; failures are surfaced in card
    /// state (`blocked_detail`) and successes through the normal Merging
    /// transition.
    #[builder(default)]
    pub reply_already_sent: bool,
}

/// Persist confirmation, call `gh pr merge --auto --squash`, record the
/// GitHub merge intent, and optionally record a post-rebase marker.
pub(super) async fn arm_direct_github_merge(req: DirectMergeArmRequest) {
    let DirectMergeArmRequest {
        work_db,
        sink,
        request_id,
        product_id,
        product_name,
        product_slug,
        work_item_id,
        pr_url,
        confirmed_revisions,
        publisher,
        event_bus,
        direct_merge_executor,
        merge_priority_labels,
        feature_flags,
        publish_reason,
        always_publish,
        release_deferred_conflict_on_refusal,
        kick_reconciler_on_error,
        after_rebase,
        pinned_design_plan_head_sha,
        caller_expected_head_sha,
        recv_instant,
        reply_already_sent,
    } = req;
    tracing::info!(
        work_item_id = %work_item_id,
        pr_url = %pr_url,
        "merge_when_ready: requesting GitHub-native merge",
    );
    // Persist what the person confirmed, bound to this request, before GitHub
    // is called so the continuation can compare.
    let confirmation = match work_db.remember_confirmed_merge_revisions(&work_item_id, &pr_url, &confirmed_revisions) {
        Ok(confirmation) => confirmation,
        Err(err) => {
            if pinned_design_plan_head_sha.is_some() {
                work_db.clear_design_plan_merge_approval_logged(&work_item_id, "direct merge did not proceed");
            }
            if reply_already_sent {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    &merge_error(
                        &work_item_id,
                        Some(&pr_url),
                        "This merge request could not be saved; try again.",
                        &err,
                    ),
                    "ci_merge_rebase_arm_failed",
                )
                .await;
            } else {
                merge_storage_error(
                    &sink,
                    &request_id,
                    &work_item_id,
                    merge_error(
                        &work_item_id,
                        Some(&pr_url),
                        "This merge request could not be saved; try again.",
                        &err,
                    ),
                );
            }
            return;
        }
    };
    let prior_intent = work_db
        .get_active_github_merge_intent(&work_item_id, &pr_url)
        .ok()
        .flatten()
        .map(|intent| intent.id);
    let expected_head_sha = pinned_design_plan_head_sha
        .as_deref()
        .or(caller_expected_head_sha.as_deref())
        .or_else(|| {
            after_rebase
                .as_ref()
                .and_then(|after| after.rebased_head_sha.as_deref())
        });
    let external_started = std::time::Instant::now();
    // A click on an old base is recorded as waiting; the poller then updates it.
    let deferred_head = match after_rebase {
        None => {
            direct_merge_executor
                .defers_for_base_update(&work_item_id, &pr_url)
                .await
        }
        Some(_) => None,
    };
    let deferred = deferred_head.is_some();
    let result = match deferred_head {
        Some(head_sha) => Err(merge_when_ready::WaitingForChecks { head_sha }.into()),
        None => {
            work_db.observe_merge_lifecycle(&work_item_id, MergeLedgerEvent::MergeAttempted, "direct_merge");
            direct_merge_executor
                .execute_matching_head(&pr_url, expected_head_sha)
                .await
        }
    };
    let failure_observation = result.as_ref().err().filter(|_| !deferred).map(|err| {
        let detail = err
            .downcast_ref::<merge_when_ready::MergeFailure>()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("{err:#}"));
        let head = err
            .downcast_ref::<merge_when_ready::MergeConflictObserved>()
            .map(|c| c.head_sha.clone())
            .or_else(|| {
                err.downcast_ref::<merge_when_ready::WaitingForChecks>()
                    .map(|w| w.head_sha.clone())
            })
            .or_else(|| {
                err.downcast_ref::<merge_when_ready::MergeabilityUnsettled>()
                    .map(|u| u.head_sha.clone())
            })
            .or_else(|| {
                err.downcast_ref::<merge_when_ready::MergeNotAnswered>()
                    .and_then(|u| u.head_sha.clone())
            })
            .or_else(|| expected_head_sha.map(str::to_owned));
        (merge_when_ready::classify_direct_merge_error(err), detail, head)
    });
    match result {
        Ok(success) => {
            if let Some(ref pinned_head) = pinned_design_plan_head_sha
                && success.head_sha != *pinned_head
            {
                if let Err(err) = work_db.record_unrecorded_merge_disarm(
                    &work_item_id,
                    &pr_url,
                    &success.head_sha,
                    prior_intent.as_deref(),
                ) {
                    tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not record the merge disarm");
                }
                work_db.clear_design_plan_merge_approval_logged(&work_item_id, "direct merge did not proceed");
                event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                let stale_msg =
                    "This design PR changed since its plan disclosures were reviewed; wait for plan review on the current commit before merging."
                        .to_owned();
                if reply_already_sent {
                    surface_ci_rebase_card_detail(
                        &work_db,
                        publisher.as_ref(),
                        &product_id,
                        &work_item_id,
                        &pr_url,
                        &stale_msg,
                        "ci_merge_rebase_arm_failed",
                    )
                    .await;
                } else {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::PlanApprovalRequired,
                        stale_msg,
                    );
                }
                return;
            }
            if let Some(ref expected_head) = caller_expected_head_sha
                && after_rebase.is_none()
                && success.head_sha != *expected_head
            {
                if let Err(err) = work_db.record_unrecorded_merge_disarm(
                    &work_item_id,
                    &pr_url,
                    &success.head_sha,
                    prior_intent.as_deref(),
                ) {
                    tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not record the merge disarm");
                }
                event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                let stale_msg =
                    "This pull request changed since you opened it; review the latest commit and try again.".to_owned();
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    ClientMergeRefusalReason::HeadChanged,
                    stale_msg,
                );
                return;
            }
            if after_rebase.as_ref().and_then(|after| after.head_sha_before.as_deref())
                == Some(success.head_sha.as_str())
            {
                if pinned_design_plan_head_sha.is_some() {
                    work_db.clear_design_plan_merge_approval_logged(&work_item_id, "direct merge did not proceed");
                }
                // GitHub already accepted `gh pr merge --auto` on the stale
                // head; record a durable disarm obligation so the poller turns
                // auto-merge off instead of leaving it armed and untracked.
                if let Err(disarm_err) = work_db.record_unrecorded_merge_disarm(
                    &work_item_id,
                    &pr_url,
                    &success.head_sha,
                    prior_intent.as_deref(),
                ) {
                    tracing::warn!(
                        work_item_id = %work_item_id,
                        pr_url = %pr_url,
                        ?disarm_err,
                        "merge_when_ready: could not record a disarm obligation after rejecting a stale-head merge",
                    );
                }
                event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                let stale_msg = "GitHub has not picked up the updated PR yet; try merging again shortly.".to_owned();
                if reply_already_sent {
                    surface_ci_rebase_card_detail(
                        &work_db,
                        publisher.as_ref(),
                        &product_id,
                        &work_item_id,
                        &pr_url,
                        &stale_msg,
                        "ci_merge_rebase_arm_failed",
                    )
                    .await;
                } else {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::HeadChanged,
                        stale_msg,
                    );
                }
                return;
            }
            tracing::info!(request_id = %request_id, elapsed_ms = external_started.elapsed().as_secs_f64() * 1000.0, "merge request external operation completed");
            let record_started = std::time::Instant::now();
            // `gh pr merge --auto --squash` has accepted a merge request for
            // this exact head. GitHub's queue/auto-merge projection lags that
            // command, so persist the request and move the card before asking
            // the poller for its first observation. A future empty probe is
            // absence, not a dequeue; the per-row intent keeps it from
            // clobbering this state until the timeline or terminal probe says
            // otherwise.
            // Queue support is not established by accepting auto-merge. The poller
            // supplies a verified repo/branch URL on its next observation.
            let detail = boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(None);
            let record = work_db.record_github_merge_intent(
                boss_work_db::GithubMergeIntentInsertInput::builder()
                    .work_item_id(work_item_id.clone())
                    .pr_url(pr_url.clone())
                    .head_sha(success.head_sha.clone())
                    .confirmation_request_id(confirmation.clone())
                    .build(),
                &detail,
            );
            let record = match record {
                Ok(record) => record,
                Err(err) => {
                    if pinned_design_plan_head_sha.is_some() {
                        work_db.clear_design_plan_merge_approval_logged(&work_item_id, "direct merge did not proceed");
                    }
                    if let Err(forget) = work_db.forget_confirmed_merge_revisions(&confirmation) {
                        tracing::warn!(work_item_id = %work_item_id, ?forget, "merge_when_ready: could not drop the unrecorded request's confirmation");
                    }
                    tracing::error!(
                        work_item_id = %work_item_id,
                        pr_url = %pr_url,
                        head_sha = %success.head_sha,
                        ?err,
                        "merge_when_ready: GitHub accepted merge request but durable intent write failed",
                    );
                    let message = "GitHub accepted the merge request, but Boss could not save it; check the PR on GitHub before trying again.".to_owned();
                    if reply_already_sent {
                        surface_ci_rebase_card_detail(
                            &work_db,
                            publisher.as_ref(),
                            &product_id,
                            &work_item_id,
                            &pr_url,
                            &message,
                            "ci_merge_rebase_arm_failed",
                        )
                        .await;
                    } else {
                        merge_storage_error(&sink, &request_id, &work_item_id, message);
                    }
                    return;
                }
            };
            tracing::info!(
                work_item_id = %work_item_id,
                pr_url = %pr_url,
                head_sha = %success.head_sha,
                inserted_intent = record.inserted,
                merge_queue_state_changed = record.merge_queue_state_changed,
                action = merge_when_ready::MergeAction::Requested.as_str(),
                "merge_when_ready: GitHub merge request recorded",
            );
            let mut after_rebase = after_rebase;
            if let Some(after) = after_rebase.as_mut() {
                after.rebased_head_sha = Some(success.head_sha.clone());
            }
            record_after_rebase(&work_db, &work_item_id, &pr_url, after_rebase.as_ref());
            if reply_already_sent && let Some(after) = after_rebase.as_ref() {
                let armed_detail = format!("Rebased onto {}; merge armed, waiting for CI", after.base_branch);
                let _ = work_db.set_ci_failure_blocked_detail(&work_item_id, &pr_url, &armed_detail);
            }
            let remembered = remember_merge_request(&work_db, &work_item_id, &pr_url, Some(&success.head_sha));
            if remembered {
                boss_engine_merge_priority_label::spawn_mark_pr_now(
                    work_db.clone(),
                    merge_priority_labels.clone(),
                    pr_url.clone(),
                    Some(feature_flags.clone()),
                );
            }
            tracing::info!(request_id = %request_id, elapsed_ms = record_started.elapsed().as_secs_f64() * 1000.0, "merge request durable write completed");
            // Acknowledge durable acceptance before publication takes the
            // shared decision-feed lock or wakes board readers.
            if !reply_already_sent {
                merge_accepted(
                    &sink,
                    &request_id,
                    work_item_id.clone(),
                    pr_url.clone(),
                    merge_when_ready::MergeAction::Requested,
                );
            }
            if let Some(recv_instant) = recv_instant {
                tracing::info!(request_id = %request_id, elapsed_ms = recv_instant.elapsed().as_secs_f64() * 1000.0, "merge request acknowledgement enqueued");
            }
            event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
            let publication_started = std::time::Instant::now();
            if always_publish || record.merge_queue_state_changed || remembered {
                publisher
                    .publish_work_item_changed(&product_id, &work_item_id, publish_reason)
                    .await;
            }
            tracing::info!(request_id = %request_id, elapsed_ms = publication_started.elapsed().as_secs_f64() * 1000.0, "merge request board publication completed");
        }
        Err(err) if err.is::<merge_when_ready::MergeNotAnswered>() => {
            let error = err
                .downcast_ref::<merge_when_ready::MergeNotAnswered>()
                .expect("typed temporary error");
            if let (Some(pinned), Some(head)) = (pinned_design_plan_head_sha.as_deref(), error.head_sha.as_deref())
                && pinned != head
            {
                work_db.clear_design_plan_merge_approval_logged(&work_item_id, "direct merge did not proceed");
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    ClientMergeRefusalReason::PlanApprovalRequired,
                    "This design PR changed since its plan disclosures were reviewed; wait for plan review on the current commit before merging."
                        .to_owned(),
                );
                return;
            }
            if let (Some(expected), Some(head)) = (caller_expected_head_sha.as_deref(), error.head_sha.as_deref())
                && after_rebase.is_none()
                && expected != head
            {
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    ClientMergeRefusalReason::HeadChanged,
                    "This pull request changed since you opened it; review the latest commit and try again.".to_owned(),
                );
                return;
            }
            waiting::accept_retry(
                &work_db,
                publisher.as_ref(),
                &event_bus,
                (&product_id, &work_item_id, &pr_url),
                (&sink, &request_id),
                (error, &confirmation),
                reply_already_sent,
            )
            .await;
            boss_engine_merge_priority_label::spawn_mark_pr_now(
                work_db.clone(),
                merge_priority_labels.clone(),
                pr_url.clone(),
                Some(feature_flags.clone()),
            );
            if let Some((classification, detail, head)) = failure_observation {
                work_db.observe_direct_merge_attempt_failed(
                    &work_item_id,
                    &pr_url,
                    "direct_merge_error",
                    classification,
                    Some(&detail),
                    head.as_deref(),
                );
            }
        }
        Err(err)
            if err.is::<merge_when_ready::WaitingForChecks>()
                || err.is::<merge_when_ready::MergeabilityUnsettled>() =>
        {
            let head_sha = err
                .downcast_ref::<merge_when_ready::WaitingForChecks>()
                .map(|w| w.head_sha.as_str())
                .or_else(|| {
                    err.downcast_ref::<merge_when_ready::MergeabilityUnsettled>()
                        .map(|u| u.head_sha.as_str())
                })
                .expect("typed waiting or unsettled result");
            if let Some(pinned) = pinned_design_plan_head_sha.as_deref()
                && pinned != head_sha
            {
                work_db.clear_design_plan_merge_approval_logged(&work_item_id, "direct merge did not proceed");
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    ClientMergeRefusalReason::PlanApprovalRequired,
                    "This design PR changed since its plan disclosures were reviewed; wait for plan review on the current commit before merging."
                        .to_owned(),
                );
                return;
            }
            if let Some(expected) = caller_expected_head_sha.as_deref()
                && after_rebase.is_none()
                && expected != head_sha
            {
                let _ = work_db.forget_confirmed_merge_revisions(&confirmation);
                refuse_merge_when_ready_typed(
                    &sink,
                    &request_id,
                    &work_item_id,
                    ClientMergeRefusalReason::HeadChanged,
                    "This pull request changed since you opened it; review the latest commit and try again.".to_owned(),
                );
                return;
            }
            waiting::accept(
                &work_db,
                publisher.as_ref(),
                &event_bus,
                (&product_id, &work_item_id, &pr_url),
                (&sink, &request_id),
                (head_sha, &confirmation),
                reply_already_sent,
            )
            .await;
            boss_engine_merge_priority_label::spawn_mark_pr_now(
                work_db.clone(),
                merge_priority_labels.clone(),
                pr_url.clone(),
                Some(feature_flags.clone()),
            );
            if let Some((classification, detail, head)) = failure_observation {
                work_db.observe_direct_merge_attempt_failed(
                    &work_item_id,
                    &pr_url,
                    "direct_merge_error",
                    classification,
                    Some(&detail),
                    head.as_deref(),
                );
            }
        }
        Err(err) => {
            if pinned_design_plan_head_sha.is_some() {
                work_db.clear_design_plan_merge_approval_logged(&work_item_id, "direct merge did not proceed");
            }
            let message = format!("{err:#}");
            tracing::warn!(
                work_item_id = %work_item_id,
                pr_url = %pr_url,
                error = %message,
                "merge_when_ready: GitHub refused the merge request",
            );
            // However the conflict was learned, a Merge gesture never asks the
            // person to resolve it: the engine starts resolution and keeps the
            // request standing, so `MergeFailure::Conflict` never reaches the card.
            let conflict_observed = err.downcast_ref::<merge_when_ready::MergeConflictObserved>();
            let is_conflict = conflict_observed.is_some()
                || matches!(
                    err.downcast_ref::<merge_when_ready::MergeFailure>(),
                    Some(merge_when_ready::MergeFailure::Conflict)
                );
            let maintenance_disabled =
                is_conflict && !work_db.product_auto_pr_maintenance_enabled(&product_id).unwrap_or(true);
            // Other refusals only start resolution when a conflict was being
            // held back (the InReview path): a merge request is what a
            // deferred conflict waits for, and GitHub can refuse the request
            // *because* of that conflict without saying so. Both `is_conflict`
            // (carrying the probed base branch and head SHA) and an open
            // conflict deferral (carrying its stored base branch) record the
            // intent immediately without spawning a multi-subprocess probe.
            let is_unanswered_or_paused = err.downcast_ref::<merge_when_ready::MergeNotAnswered>().is_some()
                || matches!(
                    err.downcast_ref::<merge_when_ready::MergeFailure>(),
                    Some(merge_when_ready::MergeFailure::Paused | merge_when_ready::MergeFailure::NotAnswered(_))
                );
            let conflict_released = if !maintenance_disabled
                && !is_unanswered_or_paused
                && (is_conflict || release_deferred_conflict_on_refusal)
            {
                start_conflict_resolution_for_merge(
                    &work_db,
                    publisher.as_ref(),
                    &event_bus,
                    (&product_id, &work_item_id, &pr_url),
                    ConflictEvidence {
                        confirmed: is_conflict,
                        base_branch: after_rebase
                            .as_ref()
                            .map(|after| after.base_branch.as_str())
                            .or_else(|| conflict_observed.and_then(|c| c.base_ref_name.as_deref())),
                        head_sha: after_rebase
                            .as_ref()
                            .and_then(|after| after.rebased_head_sha.as_deref())
                            .or_else(|| conflict_observed.map(|c| c.head_sha.as_str())),
                    },
                )
                .await
            } else {
                false
            };
            // A released conflict becomes the standing request, which keeps
            // what this request confirmed.
            if conflict_released {
                boss_engine_merge_priority_label::spawn_mark_pr_now(
                    work_db.clone(),
                    merge_priority_labels.clone(),
                    pr_url.clone(),
                    Some(feature_flags.clone()),
                );
            }
            let confirmation_kept = conflict_released
                && work_db
                    .attach_confirmed_merge_revisions(&work_item_id, &pr_url, &confirmation)
                    .unwrap_or(false);
            if !confirmation_kept {
                // The refused request never stood, so what it confirmed must
                // not carry into a later one. Only this request's snapshot
                // goes.
                if let Err(err) = work_db.forget_confirmed_merge_revisions(&confirmation) {
                    tracing::warn!(work_item_id = %work_item_id, ?err, "merge_when_ready: could not drop the refused request's confirmation");
                }
            }
            if let Some(merge_when_ready::MergeFailure::PushRestriction { github_output }) =
                err.downcast_ref::<merge_when_ready::MergeFailure>()
            {
                tracing::warn!(%work_item_id, %product_name, %product_slug, %github_output, "Repository rules refused merge");
                let _ = work_db.create_attention_item(boss_work_db::CreateAttentionItemInput {
                    work_item_id: Some(work_item_id.clone()),
                    kind: boss_engine_runtime::merge_mechanism::PUSH_RESTRICTION_ATTENTION_KIND.to_owned(),
                    title: boss_engine_runtime::merge_mechanism::PUSH_RESTRICTION_ATTENTION_TITLE.to_owned(),
                    body_markdown: boss_engine_runtime::merge_mechanism::render_push_restriction_attention_body(
                        &product_name,
                        &product_slug,
                        github_output,
                    ),
                    execution_id: None,
                    status: None,
                    resolved_at: None,
                });
            }
            // Conflict resolution owns the standing request without a refusal banner.
            if conflict_released
                && !is_conflict
                && let Err(err) = work_db.note_merge_refusal(&work_item_id, &message)
            {
                tracing::warn!(work_item_id = %work_item_id, ?err, "merge_when_ready: could not keep the refusal");
            }
            if let Some((classification, detail, head)) = failure_observation {
                work_db.observe_direct_merge_attempt_failed(
                    &work_item_id,
                    &pr_url,
                    "direct_merge_error",
                    classification,
                    Some(&detail),
                    head.as_deref(),
                );
            }
            if kick_reconciler_on_error {
                event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
            }
            // A typed conflict is handed to resolution; if automatic PR
            // repairs are turned off, say so explicitly, and if the handoff
            // cannot start for another reason, ask the person to try again.
            let error_message = if maintenance_disabled {
                AUTO_PR_MAINTENANCE_DISABLED_FOR_CONFLICT.to_owned()
            } else if is_conflict {
                MERGE_REQUEST_SAVE_FAILED.to_owned()
            } else if let Some(unanswered) = err.downcast_ref::<merge_when_ready::MergeNotAnswered>() {
                unanswered.card_message()
            } else {
                err.downcast_ref::<merge_when_ready::MergeFailure>()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "This PR could not be merged; check it on GitHub and try again.".to_owned())
            };
            if reply_already_sent {
                if !conflict_released {
                    surface_ci_rebase_card_detail(
                        &work_db,
                        publisher.as_ref(),
                        &product_id,
                        &work_item_id,
                        &pr_url,
                        &error_message,
                        "ci_merge_rebase_arm_failed",
                    )
                    .await;
                }
            } else if conflict_released {
                merge_accepted(
                    &sink,
                    &request_id,
                    work_item_id.clone(),
                    pr_url.clone(),
                    merge_when_ready::MergeAction::ResolvingConflicts,
                );
            } else {
                let refusal_reason = phone_merge::classify_direct_merge_refusal_reason(&err, maintenance_disabled);
                refuse_merge_when_ready_typed(&sink, &request_id, &work_item_id, refusal_reason, error_message);
            }
        }
    }
}

/// Optional post-rebase tracking recorded after merge is armed.
pub(super) struct AfterRebaseRecord {
    pub base_branch: String,
    pub head_sha_before: Option<String>,
    pub rebased_head_sha: Option<String>,
}

/// Bundles the per-call arguments [`handle_trunk_queue_merge`] needs beyond
/// its shared server/session handles — kept as a single struct so adding a
/// field there doesn't grow the function's argument list.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct TrunkQueueMergeRequest {
    /// The phone confirmation head; Mac requests leave this unset (bon defaults Option to None).
    pub caller_expected_head_sha: Option<String>,
    pub product_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub target_branch: String,
    /// After a CI-failure rebase, retire a stale (not live-in-queue) active
    /// intent and insert a fresh one rather than refusing the click.
    pub retire_stale_and_retry: bool,
    /// Wake the GitHub merge poller after submit. The in-review Trunk path
    /// skips this; the post-rebase path needs it so CI on the new head is
    /// observed.
    pub kick_pr_reconciler: bool,
    pub publish_reason: &'static str,
    pub after_rebase: Option<AfterRebaseRecord>,
    /// True when an early `MergeWhenReadyAccepted { action: "rebasing_onto_base" }`
    /// was already sent before the rebase started.
    #[builder(default)]
    pub reply_already_sent: bool,
    /// Reviewed design-plan head this submission is pinned to. When set, Trunk
    /// re-probes the live GitHub head immediately before submit and fails closed
    /// on mismatch or probe failure.
    pub pinned_design_plan_head_sha: Option<String>,
}

/// The card's post-rebase status while a review fix holds the merge request.
fn held_after_rebase_detail(after: &AfterRebaseRecord) -> String {
    format!(
        "Rebased onto {}; will be queued once the review fix is done",
        after.base_branch
    )
}

/// Verify a phone-confirmed head before a queue or conflict-repair intent is armed.
async fn verify_trunk_caller_head(
    server_state: &ServerState,
    pr_url: &str,
    expected: &str,
) -> Result<(), (ClientMergeRefusalReason, String)> {
    let refusal = match server_state.merge_probe.probe(pr_url).await {
        Ok(probe) => match probe.head_ref_oid.as_deref().filter(|head| !head.is_empty()) {
            Some(head) if head == expected => return Ok(()),
            Some(_) => (
                ClientMergeRefusalReason::HeadChanged,
                "This pull request changed since you opened it; review the latest commit and try again.",
            ),
            None => (
                ClientMergeRefusalReason::HeadUnknown,
                "The pull request's current commit could not be verified; try again.",
            ),
        },
        Err(_) => (
            ClientMergeRefusalReason::HeadUnknown,
            "The pull request's current commit could not be verified; try again.",
        ),
    };
    Err((refusal.0, refusal.1.to_owned()))
}

/// The `trunk_queue` branch of [`handle_merge_when_ready`]: submit the PR
/// to the product's Trunk merge queue and record a standing merge intent.
///
/// See `trunk-merge-queue-integration-queue-backed-merges-merging-ui.md`
/// §"The merge verb: submit + standing merge intent". No step here ever
/// falls back to `gh pr merge` — a submission failure (including a
/// missing/rejected Trunk API token) is a loud [`FrontendEvent::WorkError`]
/// and the task stays exactly as it was.
pub(super) async fn handle_trunk_queue_merge(
    server_state: Arc<ServerState>,
    work_db: Arc<WorkDb>,
    sink: Arc<dyn MergeReplySink>,
    request_id: String,
    req: TrunkQueueMergeRequest,
) {
    let TrunkQueueMergeRequest {
        caller_expected_head_sha,
        product_id,
        work_item_id,
        pr_url,
        target_branch,
        retire_stale_and_retry,
        kick_pr_reconciler,
        publish_reason,
        after_rebase,
        reply_already_sent,
        pinned_design_plan_head_sha,
    } = req;
    let publisher = server_state.publisher.clone();
    let has_design_plan_approval = pinned_design_plan_head_sha.is_some();
    let reply_or_surface_error = async |reason: ClientMergeRefusalReason, message: String| {
        if has_design_plan_approval {
            work_db.clear_design_plan_merge_approval_logged(&work_item_id, "trunk merge refused before submit");
        }
        if reply_already_sent {
            surface_ci_rebase_card_detail(
                &work_db,
                publisher.as_ref(),
                &product_id,
                &work_item_id,
                &pr_url,
                &message,
                "ci_merge_rebase_arm_failed",
            )
            .await;
        } else {
            refuse_merge_when_ready_typed(&sink, &request_id, &work_item_id, reason, message);
        }
    };
    let coords = match boss_engine_merge_poller::trunk_merge::parse_trunk_pr_coordinates(&pr_url) {
        Ok(coords) => coords,
        Err(err) => {
            tracing::warn!(
                %work_item_id,
                %pr_url,
                error = %err,
                outcome = "refused",
                "merge_when_ready: PR URL is not a canonical GitHub PR URL",
            );
            reply_or_surface_error(
                ClientMergeRefusalReason::NoPullRequest,
                merge_error(
                    &work_item_id,
                    Some(&pr_url),
                    "This card has an invalid PR link; correct it before merging.",
                    &err,
                ),
            )
            .await;
            return;
        }
    };
    // A pending withdrawal is already a refusal; it needs no live head probe.
    if caller_expected_head_sha.is_some()
        && work_db
            .get_active_trunk_merge_intent(&work_item_id)
            .ok()
            .flatten()
            .is_some_and(|intent| {
                intent.last_trunk_state.as_deref() == Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
            })
    {
        reply_or_surface_error(
            ClientMergeRefusalReason::QueueWithdrawalPending,
            "This PR is still leaving the merge queue; try again shortly.".to_owned(),
        )
        .await;
        return;
    }
    if let Some(expected) = caller_expected_head_sha.as_deref()
        && let Err((reason, message)) = verify_trunk_caller_head(&server_state, &pr_url, expected).await
    {
        reply_or_surface_error(reason, message).await;
        return;
    }
    let insert_input = boss_work_db::TrunkMergeIntentInsertInput::builder()
        .work_item_id(work_item_id.clone())
        .pr_url(pr_url.clone())
        .pr_number(coords.number as i64)
        .repo(format!("{}/{}", coords.owner, coords.repo))
        .target_branch(target_branch.clone())
        .build();
    let intent = match work_db.insert_trunk_merge_intent(insert_input.clone()) {
        Ok(Some(intent)) => intent,
        Ok(None) => {
            let active = match work_db.get_active_trunk_merge_intent(&work_item_id) {
                Ok(active) => active,
                Err(err) => {
                    tracing::warn!(
                        %work_item_id,
                        %pr_url,
                        error = %err,
                        outcome = "refused",
                        "merge_when_ready: failed to load active trunk merge intent after duplicate insert",
                    );
                    if reply_already_sent {
                        surface_ci_rebase_card_detail(
                            &work_db,
                            publisher.as_ref(),
                            &product_id,
                            &work_item_id,
                            &pr_url,
                            &merge_error(
                                &work_item_id,
                                Some(&pr_url),
                                "The merge request for this PR could not be loaded; try again.",
                                &err,
                            ),
                            "ci_merge_rebase_arm_failed",
                        )
                        .await;
                    } else {
                        merge_storage_error(
                            &sink,
                            &request_id,
                            &work_item_id,
                            merge_error(
                                &work_item_id,
                                Some(&pr_url),
                                "The merge request for this PR could not be loaded; try again.",
                                &err,
                            ),
                        );
                    }
                    return;
                }
            };
            match active {
                Some(active)
                    if retire_stale_and_retry
                        && boss_engine_merge_poller::trunk_merge::intent_is_live_in_queue(
                            active.last_trunk_state.as_deref(),
                        ) =>
                {
                    record_after_rebase(&work_db, &work_item_id, &pr_url, after_rebase.as_ref());
                    if reply_already_sent {
                        if let Some(after) = after_rebase.as_ref() {
                            let already_detail =
                                format!("Rebased onto {}; already in the merge queue", after.base_branch);
                            let _ = work_db.set_ci_failure_blocked_detail(&work_item_id, &pr_url, &already_detail);
                            publisher
                                .publish_work_item_changed(
                                    &product_id,
                                    &work_item_id,
                                    "ci_merge_rebase_already_enqueued",
                                )
                                .await;
                        }
                    } else {
                        merge_already_requested(
                            &sink,
                            &request_id,
                            work_item_id,
                            pr_url.clone(),
                            merge_when_ready::MergeAction::TrunkAlreadyEnqueued,
                        );
                    }
                    if kick_pr_reconciler {
                        server_state.event_bus.publish(Event::PrReconcileRequested { pr_url });
                    }
                    return;
                }
                Some(active)
                    if retire_stale_and_retry
                        && active.pr_url == pr_url
                        && boss_engine_merge_poller::trunk_merge::is_trunk_intent_held_for_review(
                            active.last_trunk_state.as_deref(),
                        ) =>
                {
                    // A review fix holds the request. Submitting now would
                    // queue the head under review; releasing the hold submits.
                    record_after_rebase(&work_db, &work_item_id, &pr_url, after_rebase.as_ref());
                    if reply_already_sent {
                        if let Some(after) = after_rebase.as_ref() {
                            let held_detail = held_after_rebase_detail(after);
                            let _ = work_db.set_ci_failure_blocked_detail(&work_item_id, &pr_url, &held_detail);
                            publisher
                                .publish_work_item_changed(&product_id, &work_item_id, "ci_merge_rebase_held")
                                .await;
                        }
                    } else {
                        merge_already_requested(
                            &sink,
                            &request_id,
                            work_item_id,
                            pr_url.clone(),
                            merge_when_ready::MergeAction::RequestRecorded,
                        );
                    }
                    if kick_pr_reconciler {
                        server_state.event_bus.publish(Event::PrReconcileRequested { pr_url });
                    }
                    return;
                }
                Some(active)
                    if retire_stale_and_retry
                        && matches!(
                            active.last_trunk_state.as_deref(),
                            Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW)
                                | Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
                                | Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_HELD_FOR_REVIEW)
                        ) =>
                {
                    // Do not retire an intent whose `cancelPullRequest` is
                    // still owed by the poller: if the replacement submit
                    // failed and rolled back, Boss would stop tracking a PR
                    // Trunk still holds.
                    tracing::warn!(
                        %work_item_id,
                        %pr_url,
                        intent_id = %active.id,
                        last_trunk_state = ?active.last_trunk_state,
                        outcome = "refused",
                        "merge_when_ready: refusing to retire trunk intent while queue cancel is still pending",
                    );
                    reply_or_surface_error(
                        ClientMergeRefusalReason::QueueWithdrawalPending,
                        rebase_arm_error(
                            after_rebase.as_ref(),
                            "a previous queue withdrawal is still pending; try again shortly",
                        ),
                    )
                    .await;
                    return;
                }
                Some(active) if retire_stale_and_retry => {
                    if let Err(err) = work_db.retire_trunk_merge_intent(&active.id, "cancelled") {
                        tracing::warn!(
                            %work_item_id,
                            %pr_url,
                            intent_id = %active.id,
                            ?err,
                            "merge_when_ready: failed to retire stale trunk merge intent before retry",
                        );
                    }
                    match work_db.insert_trunk_merge_intent(insert_input) {
                        Ok(Some(intent)) => intent,
                        _ => {
                            let msg = rebase_arm_error(after_rebase.as_ref(), "could not record trunk merge intent");
                            if reply_already_sent {
                                surface_ci_rebase_card_detail(
                                    &work_db,
                                    publisher.as_ref(),
                                    &product_id,
                                    &work_item_id,
                                    &pr_url,
                                    &msg,
                                    "ci_merge_rebase_arm_failed",
                                )
                                .await;
                            } else {
                                merge_storage_error(&sink, &request_id, &work_item_id, msg);
                            }
                            return;
                        }
                    }
                }
                Some(active) if !retire_stale_and_retry && is_parked_for_conflict(&active, &pr_url) => {
                    // The queue rejected the PR for a conflict and the intent
                    // is parked. Merge means "get this merged": start or
                    // await the resolution, or resubmit if it is mergeable.
                    // Conflict repair rewrites the head, so drop any approval
                    // recorded for this click.
                    if has_design_plan_approval {
                        work_db
                            .clear_design_plan_merge_approval_logged(&work_item_id, "trunk merge parked for conflict");
                    }
                    resume_trunk_conflict_resolution(
                        &server_state,
                        &work_db,
                        &sink,
                        &request_id,
                        (&product_id, work_item_id, pr_url),
                        reply_already_sent,
                    )
                    .await;
                    return;
                }
                Some(active)
                    if active.pr_url == pr_url
                        && active.last_trunk_state.as_deref()
                            == Some(boss_work_db::TRUNK_INTENT_AWAITING_PUBLICATION) =>
                {
                    // Pressing Merge again on a parked draft accepts its
                    // current head and restarts a stopped publication.
                    let branch_gate = server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::DRAFT_PR_ADOPTION_BRANCH_GATE_FLAG);
                    let head_branch = observed_draft_head_branch(&server_state, &work_db, &pr_url, branch_gate);
                    if hold_trunk_merge_for_draft(
                        &work_db,
                        &work_item_id,
                        &pr_url,
                        &active.id,
                        head_branch.as_deref(),
                        branch_gate,
                    ) {
                        server_state
                            .event_bus
                            .publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
                    }
                    reply_duplicate_trunk_merge_click(&sink, &request_id, work_item_id, pr_url, active);
                    return;
                }
                Some(active) => {
                    // Duplicate click: an intent is already active for this
                    // work item. Never re-submit — repeatedly POSTing the same
                    // PR to Trunk is the hazard the guard exists to prevent.
                    // Live-in-queue reports already enqueued; `merged` reports
                    // already merged; standing-request states (`failed`,
                    // `pending_failure`, superseded-by-conflict, awaiting
                    // resubmit) re-report merge_request_recorded; withdraw
                    // is a refusal because the poller is cancelling the
                    // queue entry. Design: "a second merge click on an
                    // already-active intent is a no-op that re-reports
                    // current queue state".
                    let live = boss_engine_merge_poller::trunk_merge::intent_is_live_in_queue(
                        active.last_trunk_state.as_deref(),
                    );
                    if has_design_plan_approval && !live {
                        work_db.clear_design_plan_merge_approval_logged(
                            &work_item_id,
                            "trunk duplicate click is not live in queue",
                        );
                    }
                    reply_duplicate_trunk_merge_click(&sink, &request_id, work_item_id, pr_url, active);
                    return;
                }
                None => {
                    // The insert reported a duplicate but no active row is
                    // visible now (raced with the poller retiring it, or
                    // `INSERT OR IGNORE` swallowed a genuine constraint
                    // violation unrelated to the dedup index) — do not claim
                    // success for a submission that never happened.
                    tracing::warn!(
                        %work_item_id,
                        %pr_url,
                        outcome = "refused",
                        "merge_when_ready: intent insert was ignored but no active intent was found; not reporting success",
                    );
                    let msg = if after_rebase.is_some() {
                        rebase_arm_error(after_rebase.as_ref(), "trunk merge intent insert was ignored")
                    } else {
                        "The merge request for this PR could not be saved; try again.".to_owned()
                    };
                    if reply_already_sent {
                        surface_ci_rebase_card_detail(
                            &work_db,
                            publisher.as_ref(),
                            &product_id,
                            &work_item_id,
                            &pr_url,
                            &msg,
                            "ci_merge_rebase_arm_failed",
                        )
                        .await;
                    } else {
                        merge_storage_error(&sink, &request_id, &work_item_id, msg);
                    }
                    return;
                }
            }
        }
        Err(err) => {
            tracing::warn!(
                %work_item_id,
                %pr_url,
                error = %err,
                outcome = "refused",
                "merge_when_ready: failed to record trunk merge intent",
            );
            let msg = merge_error(
                &work_item_id,
                Some(&pr_url),
                "The merge request for this PR could not be saved; try again.",
                &err,
            );
            if reply_already_sent {
                surface_ci_rebase_card_detail(
                    &work_db,
                    publisher.as_ref(),
                    &product_id,
                    &work_item_id,
                    &pr_url,
                    &msg,
                    "ci_merge_rebase_arm_failed",
                )
                .await;
            } else {
                merge_storage_error(&sink, &request_id, &work_item_id, msg);
            }
            return;
        }
    };

    // The queue refuses a draft. Keep the request until the engine publishes
    // the PR, which hands it to the queue poller to submit.
    let branch_gate = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::DRAFT_PR_ADOPTION_BRANCH_GATE_FLAG);
    let head_branch = observed_draft_head_branch(&server_state, &work_db, &pr_url, branch_gate);
    if hold_trunk_merge_for_draft(
        &work_db,
        &work_item_id,
        &pr_url,
        &intent.id,
        head_branch.as_deref(),
        branch_gate,
    ) {
        record_after_rebase(&work_db, &work_item_id, &pr_url, after_rebase.as_ref());
        remember_merge_request(&work_db, &work_item_id, &pr_url, None);
        server_state.spawn_mark_merge_priority_label(pr_url.clone());
        tracing::info!(
            %work_item_id,
            %pr_url,
            intent_id = %intent.id,
            outcome = "awaiting_publication",
            "merge_when_ready: PR is still a draft; request kept until it is published",
        );
        if !reply_already_sent {
            merge_accepted(
                &sink,
                &request_id,
                work_item_id.clone(),
                pr_url.clone(),
                merge_when_ready::MergeAction::RequestRecorded,
            );
        }
        server_state.event_bus.publish(Event::PrReconcileRequested { pr_url });
        publisher
            .publish_work_item_changed(&product_id, &work_item_id, publish_reason)
            .await;
        return;
    }

    let trunk_client = server_state.trunk_client.clone();
    let event_bus = server_state.event_bus.clone();
    let server_state_for_submit = server_state.clone();
    tracing::info!(
        %work_item_id,
        %pr_url,
        intent_id = %intent.id,
        outcome = "submitting",
        "merge_when_ready: submitting PR to Trunk merge queue",
    );
    boss_task_scope::spawn(async move {
        let repo_slug = format!("{}/{}", coords.owner, coords.repo);
        let request = boss_trunk_client::SubmitPullRequestRequest::builder()
            .repo(boss_trunk_client::TrunkRepoRef::new(
                boss_engine_merge_poller::trunk_merge::TRUNK_REPO_HOST,
                coords.owner,
                coords.repo,
            ))
            .pr(boss_trunk_client::TrunkPrRef::new(coords.number))
            .target_branch(target_branch.clone())
            .build();
        if let Some(pinned) = caller_expected_head_sha
            .as_deref()
            .or(pinned_design_plan_head_sha.as_deref())
        {
            let mut refusal_reason = ClientMergeRefusalReason::PlanApprovalRequired;
            let refusal = match server_state_for_submit.merge_probe.probe(&pr_url).await {
                Ok(probe) if probe.head_ref_oid.as_deref() == Some(pinned) => None,
                Ok(probe) => {
                    if caller_expected_head_sha.is_some() {
                        refusal_reason = if probe.head_ref_oid.is_some() {
                            ClientMergeRefusalReason::HeadChanged
                        } else {
                            ClientMergeRefusalReason::HeadUnknown
                        };
                    }
                    tracing::warn!(
                        %work_item_id,
                        %pr_url,
                        pinned_head = %pinned,
                        live_head = ?probe.head_ref_oid,
                        "merge_when_ready: refusing Trunk submit; live head moved after plan review"
                    );
                    Some(if caller_expected_head_sha.is_some() {
                        "This pull request changed since you opened it; review the latest commit and try again."
                    } else {
                        "This design PR changed since its plan disclosures were reviewed; wait for plan review on the current commit before merging."
                    })
                }
                Err(err) => {
                    if caller_expected_head_sha.is_some() {
                        refusal_reason = ClientMergeRefusalReason::HeadUnknown;
                    }
                    tracing::warn!(
                        %work_item_id,
                        %pr_url,
                        ?err,
                        "merge_when_ready: live head probe failed before Trunk submit"
                    );
                    Some(if caller_expected_head_sha.is_some() {
                        "This pull request could not be verified against GitHub; try merging again."
                    } else {
                        "This design PR could not be verified against GitHub; try merging again."
                    })
                }
            };
            if let Some(message) = refusal {
                work_db.clear_design_plan_merge_approval_logged(&work_item_id, "trunk live head not verified");
                if let Err(del_err) = work_db.delete_trunk_merge_intent(&intent.id) {
                    tracing::error!(
                        %work_item_id,
                        intent_id = %intent.id,
                        ?del_err,
                        "merge_when_ready: failed to roll back trunk merge intent after live head check",
                    );
                }
                if reply_already_sent {
                    surface_ci_rebase_card_detail(
                        &work_db,
                        publisher.as_ref(),
                        &product_id,
                        &work_item_id,
                        &pr_url,
                        message,
                        "ci_merge_rebase_arm_failed",
                    )
                    .await;
                } else {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        refusal_reason,
                        message.to_owned(),
                    );
                }
                return;
            }
        }
        work_db.observe_merge_lifecycle(&work_item_id, MergeLedgerEvent::MergeAttempted, "trunk_submit");
        match trunk_client.submit_pull_request(&request).await {
            Ok(()) => {
                work_db.observe_merge_lifecycle(&work_item_id, MergeLedgerEvent::Enqueued, "trunk_accepted");
                // Optimistically move the card into the Merging UI ahead of
                // the queue poller's first sweep. The in-review path does not
                // kick the GitHub merge poller (it only refreshes
                // GitHub-native auto-merge / merge-queue state, which a
                // `trunk_queue` product does not use, and
                // `merge_poller::update_pr_poll_state`'s
                // `preserve_merge_queue_state` gate keeps scheduled sweeps off
                // these two columns); the post-CI-rebase path sets
                // `kick_pr_reconciler` so the poller observes CI on the
                // rebased head promptly. The app is push-only, so the
                // optimistic write needs its own `work_item_changed` publish
                // to reach the Merging UI — nothing else emits one for this
                // write.
                // A review fix may have held the request while the submit was
                // in flight. The poller cancels the entry; the card must not
                // show it as queued.
                let held = work_db
                    .reowe_trunk_merge_intent_hold_cancel(&intent.id)
                    .unwrap_or_else(|err| {
                        tracing::warn!(%work_item_id, ?err, "merge_when_ready: could not check for a review hold");
                        false
                    });
                let detail = boss_engine_merge_poller::trunk_merge::optimistic_pending_detail_json_for_task(
                    &work_db,
                    &work_item_id,
                    Some(&repo_slug),
                    Some(&target_branch),
                );
                let recorded = if held {
                    Ok(false)
                } else {
                    work_db.set_task_merge_queue_state(&work_item_id, Some("queued"), Some(&detail))
                };
                if let Err(err) = &recorded {
                    tracing::error!(
                        %work_item_id,
                        ?err,
                        "merge_when_ready: trunk submit succeeded but optimistic merge_queue_state write failed",
                    );
                }
                // Trunk reports no head for the submission, so the request is
                // for the PR as the merge poller last saw it.
                record_after_rebase(&work_db, &work_item_id, &pr_url, after_rebase.as_ref());
                if reply_already_sent && let Some(after) = after_rebase.as_ref() {
                    let submitted_detail = if held {
                        held_after_rebase_detail(after)
                    } else {
                        format!(
                            "Rebased onto {}; submitted to Trunk queue, waiting for CI",
                            after.base_branch
                        )
                    };
                    let _ = work_db.set_ci_failure_blocked_detail(&work_item_id, &pr_url, &submitted_detail);
                }
                // A held request already stands. Recording it again would
                // supersede it and lose the hold the settle step releases.
                let remembered = !held && remember_merge_request(&work_db, &work_item_id, &pr_url, None);
                if remembered {
                    server_state_for_submit.spawn_mark_merge_priority_label(pr_url.clone());
                }
                tracing::info!(
                    %work_item_id,
                    %pr_url,
                    intent_id = %intent.id,
                    outcome = "submitted",
                    "merge_when_ready: submitted PR to Trunk merge queue",
                );
                if !reply_already_sent {
                    merge_accepted(
                        &sink,
                        &request_id,
                        work_item_id.clone(),
                        pr_url.clone(),
                        if held {
                            merge_when_ready::MergeAction::RequestRecorded
                        } else {
                            merge_when_ready::MergeAction::TrunkEnqueued
                        },
                    );
                }
                if kick_pr_reconciler {
                    event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
                }
                if recorded.is_ok() || remembered {
                    publisher
                        .publish_work_item_changed(&product_id, &work_item_id, publish_reason)
                        .await;
                }
            }
            Err(err) => {
                if has_design_plan_approval {
                    work_db.clear_design_plan_merge_approval_logged(&work_item_id, "trunk submit failed");
                }
                // The queue can refuse a PR because it conflicts (or while
                // GitHub's mergeability is still UNKNOWN). That is not an
                // error to show: park the submission the way a queue eviction
                // does, keep the request, and hand off to resolution or
                // durable reconciliation (whose landing resubmits the PR).
                // Response delivery is independent of conflict handling: when
                // acceptance was already sent (e.g. post-CI-rebase), only the
                // duplicate response is suppressed.
                if !matches!(
                    err,
                    boss_trunk_client::TrunkError::Auth(_) | boss_trunk_client::TrunkError::Transport(_)
                ) {
                    let probe_verdict = refusal_conflict_probe(&server_state_for_submit, &pr_url).await;
                    if (probe_verdict == TrunkRefusalProbe::Conflict
                        || (probe_verdict == TrunkRefusalProbe::Unsettled && refusal_may_be_mergeability(&err)))
                        && matches!(
                            work_db.record_trunk_merge_intent_state(
                                &intent.id,
                                boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
                            ),
                            Ok(true)
                        )
                    {
                        record_after_rebase(&work_db, &work_item_id, &pr_url, after_rebase.as_ref());
                        tracing::info!(
                            %work_item_id,
                            %pr_url,
                            intent_id = %intent.id,
                            error = %err,
                            ?probe_verdict,
                            outcome = "conflict",
                            "merge_when_ready: Trunk refused the submission over a conflict or unsettled mergeability; preserving durable continuation",
                        );
                        resume_trunk_conflict_resolution(
                            &server_state_for_submit,
                            &work_db,
                            &sink,
                            &request_id,
                            (&product_id, work_item_id, pr_url),
                            reply_already_sent,
                        )
                        .await;
                        return;
                    }
                }
                work_db.observe_merge_lifecycle_detail(
                    &work_item_id,
                    MergeLedgerEvent::AttemptFailed,
                    "trunk_submit_error",
                    Some(&format!("{err:#}")),
                );
                // Loud, no fallback to `gh pr merge`: no intent row
                // survives a failed submission.
                tracing::warn!(
                    %work_item_id,
                    %pr_url,
                    intent_id = %intent.id,
                    error = %err,
                    outcome = "refused",
                    "merge_when_ready: Trunk submitPullRequest failed; rolling back intent",
                );
                if let Err(del_err) = work_db.delete_trunk_merge_intent(&intent.id) {
                    tracing::error!(
                        %work_item_id,
                        intent_id = %intent.id,
                        ?del_err,
                        "merge_when_ready: failed to roll back trunk merge intent after a failed submit",
                    );
                    // The row is still `active` with `last_trunk_state = None`,
                    // which `intent_is_live_in_queue` treats as just-submitted.
                    // Retire it so a later click can insert a fresh intent
                    // rather than claiming the PR is already in the queue.
                    match work_db.retire_trunk_merge_intent(&intent.id, "cancelled") {
                        Ok(true) => {
                            tracing::warn!(
                                %work_item_id,
                                intent_id = %intent.id,
                                outcome = "refused",
                                "merge_when_ready: retired unsubmitted intent after rollback delete failed",
                            );
                        }
                        Ok(false) => {}
                        Err(retire_err) => {
                            tracing::error!(
                                %work_item_id,
                                intent_id = %intent.id,
                                ?retire_err,
                                "merge_when_ready: failed to retire unsubmitted intent after rollback delete failed",
                            );
                            if let Err(stamp_err) = work_db.record_trunk_merge_intent_state(
                                &intent.id,
                                boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUBMIT_FAILED,
                            ) {
                                tracing::error!(
                                    %work_item_id,
                                    intent_id = %intent.id,
                                    ?stamp_err,
                                    "merge_when_ready: failed to stamp submit_failed on unsubmitted intent",
                                );
                            }
                        }
                    }
                }
                if kick_pr_reconciler {
                    event_bus.publish(Event::PrReconcileRequested { pr_url: pr_url.clone() });
                }
                let user_message = if matches!(err, boss_trunk_client::TrunkError::Auth(_)) {
                    "This PR could not be queued; reconnect Trunk and try again."
                } else {
                    "This PR could not be added to the merge queue; try again shortly."
                };
                let error_message = merge_error(&work_item_id, Some(&pr_url), user_message, &err);
                if reply_already_sent {
                    surface_ci_rebase_card_detail(
                        &work_db,
                        publisher.as_ref(),
                        &product_id,
                        &work_item_id,
                        &pr_url,
                        &error_message,
                        "ci_merge_rebase_arm_failed",
                    )
                    .await;
                } else {
                    refuse_merge_when_ready_typed(
                        &sink,
                        &request_id,
                        &work_item_id,
                        ClientMergeRefusalReason::GithubRefused,
                        error_message,
                    );
                }
            }
        }
    });
}

/// Read the PR's observed head branch when this Merge press may adopt an
/// unused draft intent. With the branch gate off, or when the intent was
/// already adopted, no extra GitHub read is needed.
fn observed_draft_head_branch(
    server_state: &ServerState,
    work_db: &WorkDb,
    pr_url: &str,
    branch_gate_enabled: bool,
) -> Option<String> {
    if !branch_gate_enabled || !work_db.draft_pr_adoption_pending(pr_url).unwrap_or(false) {
        return None;
    }
    server_state
        .pr_state_checker
        .inspect(pr_url)
        .ok()
        .and_then(|inspect| inspect.head_ref_name)
}

fn hold_trunk_merge_for_draft(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    intent_id: &str,
    head_branch: Option<&str>,
    branch_gate_enabled: bool,
) -> bool {
    let held = || -> anyhow::Result<bool> {
        let head = work_db
            .get_pr_status_snapshot(work_item_id)?
            .and_then(|snapshot| snapshot.head_sha)
            .unwrap_or_default();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        work_db.accept_draft_pr_for_merge_with_policy(pr_url, &head, head_branch, branch_gate_enabled, now)?;
        work_db.hold_trunk_intent_for_draft(intent_id, pr_url)
    };
    held().unwrap_or_else(|err| {
        tracing::warn!(%work_item_id, %pr_url, ?err, "merge_when_ready: could not hold the merge of a draft PR");
        false
    })
}

fn record_after_rebase(work_db: &WorkDb, work_item_id: &str, pr_url: &str, after_rebase: Option<&AfterRebaseRecord>) {
    if let Err(err) = work_db.finish_merge_preparation(work_item_id, pr_url) {
        tracing::warn!(%work_item_id, %err, "could not finish merge preparation");
    }
    // Every caller reaches here only once a merge request was accepted, which
    // supersedes an earlier failed CI-merge rebase report for this work item.
    if let Err(err) = work_db.resolve_work_item_attention_kind(
        work_item_id,
        boss_engine_storage_values::attention_kinds::CI_MERGE_REBASE_FAILED_ATTENTION_KIND,
    ) {
        tracing::warn!(
            %work_item_id,
            %pr_url,
            ?err,
            "merge_when_ready: failed to resolve ci_merge_rebase_failed attention after accepted merge",
        );
    }
    let Some(after) = after_rebase else {
        return;
    };
    if let Err(err) = work_db.record_ci_merge_rebase(
        work_item_id,
        pr_url,
        &after.base_branch,
        after.head_sha_before.as_deref(),
        after.rebased_head_sha.as_deref(),
    ) {
        tracing::warn!(%work_item_id, ?err, "merge_when_ready: failed to record post-rebase tracking");
    }
}

fn rebase_arm_error(after_rebase: Option<&AfterRebaseRecord>, detail: &str) -> String {
    tracing::warn!(rebased = after_rebase.is_some(), %detail, "Could not request merge after rebase");
    "This PR was not queued for merging; try again shortly.".to_owned()
}

/// Reply to a Merge click when an active trunk merge intent already exists
/// for this work item. Never calls `submitPullRequest`. Distinguishes
/// "already in the queue" from "intent exists but is not advancing" so
/// a click is never reported as a submission that did not happen.
pub(super) fn reply_duplicate_trunk_merge_click(
    sink: &dyn MergeReplySink,
    request_id: &str,
    work_item_id: String,
    pr_url: String,
    active: boss_work_db::TrunkMergeIntent,
) {
    if active.pr_url != pr_url {
        tracing::warn!(
            %work_item_id,
            requested_pr_url = %pr_url,
            active_pr_url = %active.pr_url,
            intent_id = %active.id,
            last_trunk_state = ?active.last_trunk_state,
            outcome = "refused",
            "merge_when_ready: duplicate click refused; active intent is for a different PR",
        );
        refuse_merge_when_ready_typed(
            sink,
            request_id,
            &work_item_id,
            ClientMergeRefusalReason::QueueWithdrawalPending,
            "Another PR still has a merge request on this card; cancel that request before merging this PR.".to_owned(),
        );
        return;
    }
    if boss_engine_merge_poller::trunk_merge::intent_is_live_in_queue(active.last_trunk_state.as_deref()) {
        tracing::info!(
            %work_item_id,
            %pr_url,
            intent_id = %active.id,
            last_trunk_state = ?active.last_trunk_state,
            outcome = "already_enqueued",
            "merge_when_ready: duplicate click; PR already in Trunk merge queue, not re-submitted",
        );
        merge_already_requested(
            sink,
            request_id,
            work_item_id,
            pr_url,
            merge_when_ready::MergeAction::TrunkAlreadyEnqueued,
        );
        return;
    }
    let state = active.last_trunk_state.as_deref().unwrap_or("unknown");
    tracing::warn!(
        %work_item_id,
        %pr_url,
        intent_id = %active.id,
        last_trunk_state = %state,
        outcome = "stuck",
        "merge_when_ready: duplicate click; intent is not in the Trunk queue, not reporting success and not re-submitting",
    );
    if state == "merged" {
        merge_already_merged(sink, request_id, work_item_id, pr_url);
    } else if state == boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_WITHDRAW {
        refuse_merge_when_ready_typed(
            sink,
            request_id,
            &work_item_id,
            ClientMergeRefusalReason::QueueWithdrawalPending,
            "This PR is still leaving the merge queue; try again shortly.".to_owned(),
        );
    } else if matches!(
        state,
        "failed"
            | "pending_failure"
            | boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT
            | boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT
            | boss_work_db::TRUNK_INTENT_AWAITING_PUBLICATION
            | boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_HELD_FOR_REVIEW
            | boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_HELD_CANCELLED
    ) {
        // A standing request is status, not a fresh queue submission.
        merge_already_requested(
            sink,
            request_id,
            work_item_id,
            pr_url,
            merge_when_ready::MergeAction::RequestRecorded,
        );
    } else {
        refuse_merge_when_ready_typed(
            sink,
            request_id,
            &work_item_id,
            ClientMergeRefusalReason::GithubRefused,
            "This PR is no longer in the merge queue; check it on GitHub before trying again.".to_owned(),
        );
    }
}

/// Pre-branch Merge-click refusal: log a production-visible record, then
/// send the matching `WorkError`.
pub(super) fn refuse_merge_when_ready_typed(
    sink: &dyn MergeReplySink,
    request_id: &str,
    work_item_id: &str,
    reason: ClientMergeRefusalReason,
    message: String,
) {
    tracing::warn!(
        %work_item_id,
        reason = %message,
        outcome = "refused",
        "merge_when_ready: refused",
    );
    sink.reply(
        request_id,
        phone_merge::SharedMergeOutcome::Refused {
            work_item_id: work_item_id.to_owned(),
            reason,
            detail: message.clone(),
        },
    );
}

pub(super) async fn handle_open_review_terminal(ctx: Dispatch, req: boss_protocol::rpc::OpenReviewTerminal) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let boss_protocol::rpc::OpenReviewTerminal { work_item_id } = req;
    let progress = TerminalPreparation::new(sink.clone(), request_id.clone(), work_item_id.clone());
    let details = progress
        .run("Finding PR workspace details", async {
            let work_item_id = server_state.resolve_work_item_id(&work_item_id).await?;
            let item = work_db.get_work_item(&work_item_id)?;
            let task = match item {
                WorkItem::Task(task) | WorkItem::Chore(task) => task,
                _ => anyhow::bail!("Terminal only supports tasks and chores"),
            };
            let pr_url = task
                .pr_url
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("The task has no PR URL"))?;
            let product = work_db
                .get_product(&task.product_id)?
                .ok_or_else(|| anyhow::anyhow!("The task's product was not found"))?;
            let repo_url = task
                .repo_remote_url
                .filter(|s| !s.is_empty())
                .or_else(|| product.repo_remote_url.filter(|s| !s.is_empty()))
                .ok_or_else(|| anyhow::anyhow!("The task has no repository URL"))?;
            Ok((work_item_id, pr_url, repo_url))
        })
        .await;
    let (work_item_id, pr_url, repo_remote_url) = match details {
        Ok(details) => details,
        Err(err) => {
            send_work_error(&sink, &request_id, format!("{err:#}"));
            return;
        }
    };
    let cube_client = server_state.cube_client.clone();
    boss_task_scope::spawn(async move {
        match open_review_terminal_async(&cube_client, &repo_remote_url, &pr_url, &work_item_id, &progress).await {
            Ok((workspace_path, lease_id)) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::ReviewTerminalReady {
                        work_item_id,
                        workspace_path,
                        lease_id,
                    },
                );
            }
            Err(err) => send_work_error(&sink, &request_id, format!("{err:#}")),
        }
    });
}

/// Open a terminal into a work item's already-live execution workspace
/// (Doing-column debugging affordance). Unlike `handle_open_review_terminal`,
/// this never leases a new workspace — it reads `workspace_path` off the
/// existing `running`/`waiting_human` execution row, which the worker's
/// own pane is already using. Sending back the path is enough; there is
/// no matching release handler because the lease belongs to the worker,
/// not to this terminal window.
pub(super) async fn handle_open_live_workspace_terminal(
    ctx: Dispatch,
    req: boss_protocol::rpc::OpenLiveWorkspaceTerminal,
) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let boss_protocol::rpc::OpenLiveWorkspaceTerminal { work_item_id } = req;
    let work_item_id = match server_state.resolve_work_item_id(&work_item_id).await {
        Ok(id) => id,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    let execution = match work_db.get_live_execution_for_work_item(&work_item_id, "") {
        Ok(Some(execution)) => execution,
        Ok(None) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: "open_live_workspace_terminal: work item has no live execution".to_owned(),
                },
            );
            return;
        }
        Err(err) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: format!("open_live_workspace_terminal: {err}"),
                },
            );
            return;
        }
    };
    let workspace_path = match execution.workspace_path.filter(|s| !s.is_empty()) {
        Some(path) => path,
        None => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: "open_live_workspace_terminal: live execution has no leased workspace".to_owned(),
                },
            );
            return;
        }
    };
    send_response(
        &sink,
        &request_id,
        FrontendEvent::LiveWorkspaceTerminalReady {
            work_item_id,
            workspace_path,
        },
    );
}

pub(super) async fn handle_release_review_terminal(ctx: Dispatch, req: boss_protocol::rpc::ReleaseReviewTerminal) {
    let Dispatch { server_state, .. } = ctx;
    let boss_protocol::rpc::ReleaseReviewTerminal { lease_id } = req;
    {
        let cube_client = server_state.cube_client.clone();
        boss_task_scope::spawn(async move {
            if let Err(err) = cube_client.release_workspace(&lease_id).await {
                tracing::warn!(
                    %lease_id,
                    ?err,
                    "release_review_terminal: workspace release failed"
                );
            }
        });
        // fire-and-forget: no reply sent
    }
}

#[cfg(test)]
mod trunk_queue_tests;
