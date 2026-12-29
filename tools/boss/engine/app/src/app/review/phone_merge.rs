//! Shared typed reply bridge and caller-scoped idempotency for phone
//! `BoardService.MergeWhenReady`, routing through [`super::execute_merge_when_ready`].

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use boss_client_grpc::{
    BoardWriteCaller, ClientMergeOutcome, ClientMergeRefusalReason, ClientMergeWhenReadyRequest,
    ClientMergeWhenReadyResponse, Status as GrpcStatus,
};
use tokio::sync::{oneshot, watch};

use super::*;

pub(super) const PHONE_MERGE_REQUEST_PREFIX: &str = "phone-merge:";
const MAX_CACHED_IDEMPOTENCY_RESPONSES: usize = 4096;

/// Typed outcome captured by the shared merge path before transport encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SharedMergeOutcome {
    Accepted {
        work_item_id: String,
        detail: String,
    },
    AlreadyRequested {
        work_item_id: String,
        detail: String,
    },
    AlreadyMerged {
        work_item_id: String,
        detail: String,
    },
    Refused {
        work_item_id: String,
        reason: ClientMergeRefusalReason,
        detail: String,
    },
    StorageError {
        message: String,
    },
}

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

#[derive(Clone, PartialEq, Eq)]
struct RequestFingerprint {
    work_item_id: String,
    expected_head_sha: String,
}

type InFlightResult = Result<ClientMergeWhenReadyResponse, GrpcStatus>;

enum IdempotencyEntry {
    InFlight {
        fingerprint: RequestFingerprint,
        rx: watch::Receiver<Option<InFlightResult>>,
    },
    Completed {
        fingerprint: RequestFingerprint,
        response: ClientMergeWhenReadyResponse,
    },
}

#[derive(Default)]
struct IdempotencyState {
    entries: HashMap<(String, String), IdempotencyEntry>,
    completed_order: VecDeque<(String, String)>,
}

/// Caller-scoped idempotency store for `BoardService.MergeWhenReady`.
///
/// Coalesces concurrent identical retries onto one engine call, replays
/// completed responses across lost replies, and returns `ALREADY_EXISTS` when a
/// caller reuses `client_request_id` for a different item or expected head.
#[derive(Default)]
pub(crate) struct PhoneMergeIdempotencyStore {
    inner: Mutex<IdempotencyState>,
}

struct InFlightCleanup<'a> {
    store: &'a PhoneMergeIdempotencyStore,
    key: Option<(String, String)>,
}

impl Drop for InFlightCleanup<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut guard = self.store.inner.lock().expect("phone merge idempotency lock");
            if matches!(guard.entries.get(&key), Some(IdempotencyEntry::InFlight { .. })) {
                guard.entries.remove(&key);
            }
        }
    }
}

enum IdempotencyAction {
    Replay(ClientMergeWhenReadyResponse),
    Join(watch::Receiver<Option<InFlightResult>>),
    Start(watch::Sender<Option<InFlightResult>>),
}

impl PhoneMergeIdempotencyStore {
    fn lookup_or_begin(
        &self,
        key: &(String, String),
        fingerprint: &RequestFingerprint,
    ) -> Result<IdempotencyAction, Box<GrpcStatus>> {
        let mut guard = self.inner.lock().expect("phone merge idempotency lock");
        match guard.entries.get(key) {
            Some(IdempotencyEntry::Completed {
                fingerprint: existing,
                response,
            }) => {
                if existing != fingerprint {
                    return Err(Box::new(GrpcStatus::already_exists(
                        "client_request_id was already used with different merge parameters",
                    )));
                }
                Ok(IdempotencyAction::Replay(response.clone()))
            }
            Some(IdempotencyEntry::InFlight {
                fingerprint: existing,
                rx,
            }) => {
                if existing != fingerprint {
                    return Err(Box::new(GrpcStatus::already_exists(
                        "client_request_id is already in flight with different merge parameters",
                    )));
                }
                Ok(IdempotencyAction::Join(rx.clone()))
            }
            None => {
                let (tx, rx) = watch::channel(None);
                guard.entries.insert(
                    key.clone(),
                    IdempotencyEntry::InFlight {
                        fingerprint: fingerprint.clone(),
                        rx,
                    },
                );
                Ok(IdempotencyAction::Start(tx))
            }
        }
    }

    fn finish(
        &self,
        key: (String, String),
        fingerprint: RequestFingerprint,
        tx: watch::Sender<Option<InFlightResult>>,
        result: &Result<ClientMergeWhenReadyResponse, Box<GrpcStatus>>,
    ) {
        match result {
            Ok(response) => {
                let mut guard = self.inner.lock().expect("phone merge idempotency lock");
                guard.entries.insert(
                    key.clone(),
                    IdempotencyEntry::Completed {
                        fingerprint,
                        response: response.clone(),
                    },
                );
                guard.completed_order.push_back(key);
                while guard.completed_order.len() > MAX_CACHED_IDEMPOTENCY_RESPONSES {
                    if let Some(oldest) = guard.completed_order.pop_front()
                        && matches!(guard.entries.get(&oldest), Some(IdempotencyEntry::Completed { .. }))
                    {
                        guard.entries.remove(&oldest);
                    }
                }
                let _ = tx.send(Some(Ok(response.clone())));
            }
            Err(status) => {
                let mut guard = self.inner.lock().expect("phone merge idempotency lock");
                guard.entries.remove(&key);
                let _ = tx.send(Some(Err((**status).clone())));
            }
        }
    }

    pub(crate) async fn execute<F, Fut>(
        &self,
        caller_scope: String,
        request: &ClientMergeWhenReadyRequest,
        run: F,
    ) -> Result<ClientMergeWhenReadyResponse, Box<GrpcStatus>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<ClientMergeWhenReadyResponse, Box<GrpcStatus>>>,
    {
        let key = (caller_scope, request.client_request_id.clone());
        let fingerprint = RequestFingerprint {
            work_item_id: request.work_item_id.clone(),
            expected_head_sha: request.expected_head_sha.clone(),
        };
        let tx = match self.lookup_or_begin(&key, &fingerprint)? {
            IdempotencyAction::Replay(response) => return Ok(response),
            IdempotencyAction::Join(mut rx) => loop {
                if let Some(done) = rx.borrow().as_ref() {
                    return done.clone().map_err(Box::new);
                }
                if rx.changed().await.is_err() {
                    if let Some(done) = rx.borrow().as_ref() {
                        return done.clone().map_err(Box::new);
                    }
                    return Err(Box::new(GrpcStatus::unavailable(
                        "in-flight merge request ended before completion",
                    )));
                }
            },
            IdempotencyAction::Start(tx) => tx,
        };

        let mut cleanup = InFlightCleanup {
            store: self,
            key: Some(key.clone()),
        };
        let result = run().await;
        cleanup.key = None;
        self.finish(key, fingerprint, tx, &result);
        result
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
