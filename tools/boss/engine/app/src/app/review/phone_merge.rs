//! Shared typed reply bridge and caller-scoped idempotency for phone
//! `BoardService.MergeWhenReady`, routing through [`super::execute_merge_when_ready`].

use super::*;
use boss_client_grpc::{
    BoardWriteCaller, ClientMergeOutcome, ClientMergeRefusalReason, ClientMergeWhenReadyRequest,
    ClientMergeWhenReadyResponse, Status as GrpcStatus,
};
pub(super) use boss_merge_request::SharedMergeOutcome;

pub(super) fn action_detail(action: &merge_when_ready::MergeAction) -> &'static str {
    match action {
        merge_when_ready::MergeAction::Requested => "Merge requested; Boss will merge once required checks pass.",
        merge_when_ready::MergeAction::ResolvingConflicts => "Merge requested; Boss is resolving merge conflicts.",
        merge_when_ready::MergeAction::RequestRecorded => "Merge request is recorded and standing.",
        merge_when_ready::MergeAction::AlreadyMerged => "The pull request has already been merged.",
        merge_when_ready::MergeAction::RebaseWaitingForChecks => {
            "Merge requested; waiting for checks on the rebased pull request."
        }
        merge_when_ready::MergeAction::InProgress => "Merge preparation is already in progress.",
        merge_when_ready::MergeAction::TrunkEnqueued => "Submitted to the Trunk merge queue.",
        merge_when_ready::MergeAction::TrunkAlreadyEnqueued => "Already in the Trunk merge queue.",
        merge_when_ready::MergeAction::RebasingOntoBase => {
            "Updating the pull request onto its base branch before merging."
        }
    }
}

pub(super) fn classify_direct_merge_refusal_reason(
    err: &anyhow::Error,
    maintenance_disabled: bool,
) -> ClientMergeRefusalReason {
    if maintenance_disabled {
        return ClientMergeRefusalReason::ConflictMaintenanceDisabled;
    }
    match err.downcast_ref::<merge_when_ready::MergeFailure>() {
        Some(merge_when_ready::MergeFailure::HeadChanged) => ClientMergeRefusalReason::HeadChanged,
        Some(merge_when_ready::MergeFailure::MissingHead) => ClientMergeRefusalReason::HeadUnknown,
        Some(merge_when_ready::MergeFailure::Closed) => ClientMergeRefusalReason::PrClosed,
        Some(merge_when_ready::MergeFailure::ChangesRequested) => ClientMergeRefusalReason::ChangesRequested,
        Some(merge_when_ready::MergeFailure::FailedChecks) => ClientMergeRefusalReason::ChecksFailing,
        Some(_) | None => ClientMergeRefusalReason::GithubRefused,
    }
}

/// Execute `BoardService.MergeWhenReady` through the shared engine merge path.
pub(crate) async fn execute_phone_merge_when_ready(
    server_state: &Arc<ServerState>,
    auth_store: &boss_client_auth::ClientAuthStore,
    caller: BoardWriteCaller,
    request: ClientMergeWhenReadyRequest,
) -> Result<ClientMergeWhenReadyResponse, Box<GrpcStatus>> {
    let work_db = server_state.work_db.clone();
    let requested_id = request.work_item_id.clone();
    let auth_for_lookup = auth_store.clone();
    let caller_for_lookup = caller.clone();
    let (root_id, surface_override) = tokio::task::spawn_blocking(move || {
        let root_id = work_db.resolve_task_chain_root(&requested_id).map_err(|error| {
            tracing::error!(%error, work_item_id = %requested_id, "failed to resolve work item chain root for MergeWhenReady");
            Box::new(GrpcStatus::internal("work item storage is unavailable"))
        })?;
        let Some(root_id) = root_id else {
            return Err(Box::new(GrpcStatus::not_found(format!(
                "work item {requested_id} not found"
            ))));
        };
        let surface_override = match &caller_for_lookup {
            BoardWriteCaller::PairedDevice { device_id } => {
                let is_ios = auth_for_lookup
                    .list_devices(true)
                    .ok()
                    .into_iter()
                    .flatten()
                    .find(|d| d.device_id == *device_id)
                    .is_some_and(|d| d.platform.eq_ignore_ascii_case("ios"));
                Some(if is_ios { "ios_app" } else { "paired_device" })
            }
            BoardWriteCaller::LocalOperator { .. } => None,
        };
        Ok((root_id, surface_override))
    })
    .await
    .map_err(|error| Box::new(GrpcStatus::internal(error.to_string())))??;

    let (actor, surface, basis, is_deliberate_human_caller) = match &caller {
        BoardWriteCaller::PairedDevice { device_id } => (
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            surface_override.unwrap_or("paired_device"),
            format!(
                "client_grpc:merge_when_ready device_id={device_id} client_request_id={}",
                request.client_request_id
            ),
            true,
        ),
        BoardWriteCaller::LocalOperator { pid } => {
            let actor = resolve_status_actor(server_state, *pid);
            let human = matches!(server_state.classify_peer(*pid), PeerClass::Other)
                && actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN;
            (
                actor,
                "client_grpc_local",
                format!(
                    "client_grpc:merge_when_ready local_pid={} client_request_id={}",
                    pid.map_or_else(|| "unknown".to_owned(), |p| p.to_string()),
                    request.client_request_id
                ),
                human,
            )
        }
    };

    let (sink, reply) = super::reply::phone_reply();
    let internal_request_id = request.client_request_id.clone();
    let design_plan_consent =
        request
            .design_plan_consent
            .clone()
            .map(|consent| boss_protocol::DesignPlanMergeConsent {
                proposal_id: consent.proposal_id,
                pr_url: consent.pr_url,
                reviewed_head_sha: consent.reviewed_head_sha,
            });

    super::execute_merge_when_ready(
        super::MergeExecutionInput::builder()
            .server_state(server_state.clone())
            .work_db(server_state.work_db.clone())
            .sink(sink)
            .request_id(internal_request_id)
            .recv_instant(std::time::Instant::now())
            .work_item_id(root_id.clone())
            .maybe_design_plan_consent(design_plan_consent)
            .expected_head_sha(request.expected_head_sha.clone())
            .actor(actor)
            .surface(surface)
            .basis(basis)
            .is_deliberate_human_caller(is_deliberate_human_caller)
            .build(),
    )
    .await;

    match reply.await.map_err(|_| {
        Box::new(GrpcStatus::internal(
            "Merge request ended before an outcome was recorded; try again.",
        ))
    })? {
        SharedMergeOutcome::Accepted { detail, .. } => Ok(ClientMergeWhenReadyResponse {
            root_id,
            client_request_id: request.client_request_id,
            outcome: ClientMergeOutcome::Accepted.into(),
            refusal_reason: ClientMergeRefusalReason::Unspecified.into(),
            detail,
        }),
        SharedMergeOutcome::AlreadyRequested { detail, .. } => Ok(ClientMergeWhenReadyResponse {
            root_id,
            client_request_id: request.client_request_id,
            outcome: ClientMergeOutcome::AlreadyRequested.into(),
            refusal_reason: ClientMergeRefusalReason::Unspecified.into(),
            detail,
        }),
        SharedMergeOutcome::AlreadyMerged { detail, .. } => Ok(ClientMergeWhenReadyResponse {
            root_id,
            client_request_id: request.client_request_id,
            outcome: ClientMergeOutcome::AlreadyMerged.into(),
            refusal_reason: ClientMergeRefusalReason::Unspecified.into(),
            detail,
        }),
        SharedMergeOutcome::Refused { reason, detail, .. } => Ok(ClientMergeWhenReadyResponse {
            root_id,
            client_request_id: request.client_request_id,
            outcome: ClientMergeOutcome::Refused.into(),
            refusal_reason: reason.into(),
            detail,
        }),
        SharedMergeOutcome::ConfirmationRequired { .. } => Ok(ClientMergeWhenReadyResponse {
            root_id,
            client_request_id: request.client_request_id,
            outcome: ClientMergeOutcome::Refused.into(),
            refusal_reason: ClientMergeRefusalReason::OpenRevisions.into(),
            detail: "Wait for open revisions on this item to finish before merging.".to_owned(),
        }),
        SharedMergeOutcome::StorageError { message } => Err(Box::new(GrpcStatus::internal(message))),
    }
}
