//! Merge admission, typed outcomes and caller-scoped request replay.
mod eligibility;
use boss_protocol_client::v1::MergeRefusalReason as ClientMergeRefusalReason;
use boss_protocol_client::v1::{
    MergeWhenReadyRequest as ClientMergeWhenReadyRequest, MergeWhenReadyResponse as ClientMergeWhenReadyResponse,
};
pub use eligibility::{
    AUTO_PR_MAINTENANCE_DISABLED_MESSAGE, MergeGateFacts, QueueGate, evaluate_merge_gates, has_known_merge_conflict,
};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tonic::Status as GrpcStatus;
const MAX_CACHED_IDEMPOTENCY_RESPONSES: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
struct RequestFingerprint {
    work_item_id: String,
    expected_head_sha: String,
    design_plan_consent: Option<(String, String, String)>,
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
#[derive(Clone, Default)]
pub struct PhoneMergeIdempotencyStore {
    inner: Arc<Mutex<IdempotencyState>>,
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

    /// The execution closure is owned by a task, independently of any RPC waiter.
    pub async fn execute<F, Fut>(
        &self,
        caller_scope: String,
        request: &ClientMergeWhenReadyRequest,
        run: F,
    ) -> Result<ClientMergeWhenReadyResponse, Box<GrpcStatus>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<ClientMergeWhenReadyResponse, Box<GrpcStatus>>> + Send + 'static,
    {
        let key = (caller_scope, request.client_request_id.clone());
        let fingerprint = RequestFingerprint {
            work_item_id: request.work_item_id.clone(),
            expected_head_sha: request.expected_head_sha.clone(),
            design_plan_consent: request.design_plan_consent.as_ref().map(|consent| {
                (
                    consent.proposal_id.clone(),
                    consent.pr_url.clone(),
                    consent.reviewed_head_sha.clone(),
                )
            }),
        };
        let mut rx = match self.lookup_or_begin(&key, &fingerprint)? {
            IdempotencyAction::Replay(response) => return Ok(response),
            IdempotencyAction::Join(rx) => rx,
            IdempotencyAction::Start(tx) => {
                let rx = tx.subscribe();
                let store = self.clone();
                // Retain ownership even if every caller disconnects. Joining the
                // execution task also turns a panic into an observable outcome.
                tokio::spawn(async move {
                    let result = match tokio::spawn(async move { run().await }).await {
                        Ok(result) => result,
                        Err(error) => Err(Box::new(GrpcStatus::internal(error.to_string()))),
                    };
                    store.finish(key, fingerprint, tx, &result);
                });
                rx
            }
        };
        loop {
            if let Some(done) = rx.borrow().as_ref() {
                return done.clone().map_err(Box::new);
            }
            if rx.changed().await.is_err() {
                return Err(Box::new(GrpcStatus::unavailable(
                    "merge execution ended without an outcome",
                )));
            }
        }
    }
}

/// Typed outcome captured by the shared merge path before transport encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedMergeOutcome {
    Accepted {
        work_item_id: String,
        pr_url: String,
        action: String,
        detail: String,
    },
    AlreadyRequested {
        work_item_id: String,
        pr_url: String,
        action: String,
        detail: String,
    },
    AlreadyMerged {
        work_item_id: String,
        pr_url: String,
        action: String,
        detail: String,
    },
    Refused {
        work_item_id: String,
        reason: ClientMergeRefusalReason,
        detail: String,
    },
    ConfirmationRequired {
        work_item_id: String,
        revisions: Vec<boss_protocol::OpenMergeRevision>,
    },
    StorageError {
        message: String,
    },
}

#[cfg(test)]
mod tests;
