//! Shared typed reply bridge and caller-scoped idempotency for phone
//! `BoardService.MergeWhenReady`, routing through [`super::execute_merge_when_ready`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use boss_client_grpc::{
    BoardWriteCaller, ClientMergeOutcome, ClientMergeRefusalReason, ClientMergeWhenReadyRequest,
    ClientMergeWhenReadyResponse, Status as GrpcStatus,
};
use tokio::sync::oneshot;

use super::*;

pub(super) const PHONE_MERGE_REQUEST_PREFIX: &str = "phone-merge:";

pub(super) use boss_merge_request::SharedMergeOutcome;

static NEXT_PHONE_MERGE_SEQ: AtomicU64 = AtomicU64::new(1);
static PHONE_MERGE_REPLIES: LazyLock<Mutex<HashMap<String, oneshot::Sender<SharedMergeOutcome>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct PhoneMergeReplyGuard {
    request_id: String,
    rx: Option<oneshot::Receiver<SharedMergeOutcome>>,
}

impl PhoneMergeReplyGuard {
    pub(super) fn register() -> (String, Self) {
        let seq = NEXT_PHONE_MERGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("{PHONE_MERGE_REQUEST_PREFIX}{seq}");
        let (tx, rx) = oneshot::channel();
        PHONE_MERGE_REPLIES
            .lock()
            .expect("phone merge reply registry lock")
            .insert(request_id.clone(), tx);
        (
            request_id.clone(),
            Self {
                request_id,
                rx: Some(rx),
            },
        )
    }

    pub(super) async fn wait(mut self) -> Result<SharedMergeOutcome, Box<GrpcStatus>> {
        let rx = self.rx.take().expect("phone merge reply awaited once");
        rx.await
            .map_err(|_| Box::new(GrpcStatus::internal("merge request ended without producing an outcome")))
    }
}

impl Drop for PhoneMergeReplyGuard {
    fn drop(&mut self) {
        PHONE_MERGE_REPLIES
            .lock()
            .expect("phone merge reply registry lock")
            .remove(&self.request_id);
    }
}

pub(super) fn deliver_phone_outcome(request_id: &str, outcome: SharedMergeOutcome) {
    if !request_id.starts_with(PHONE_MERGE_REQUEST_PREFIX) {
        return;
    }
    if let Some(tx) = PHONE_MERGE_REPLIES
        .lock()
        .expect("phone merge reply registry lock")
        .remove(request_id)
    {
        let _ = tx.send(outcome);
    }
}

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

    let (internal_request_id, reply_guard) = PhoneMergeReplyGuard::register();
    let (closed_tx, _closed_rx) = oneshot::channel();
    let sink = Arc::new(SessionSink::new(closed_tx, server_state.metrics.clone()));

    super::execute_merge_when_ready(
        super::MergeExecutionInput::builder()
            .server_state(server_state.clone())
            .work_db(server_state.work_db.clone())
            .sink(sink)
            .request_id(internal_request_id)
            .recv_instant(std::time::Instant::now())
            .work_item_id(root_id.clone())
            .expected_head_sha(request.expected_head_sha.clone())
            .actor(actor)
            .surface(surface)
            .basis(basis)
            .is_deliberate_human_caller(is_deliberate_human_caller)
            .build(),
    )
    .await;

    match reply_guard.wait().await? {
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
        SharedMergeOutcome::StorageError { message } => Err(Box::new(GrpcStatus::internal(message))),
    }
}
