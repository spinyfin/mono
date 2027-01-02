//! Session operations share the existing durable pairing and revocation store.

use std::time::{SystemTime, UNIX_EPOCH};

use boss_client_auth::{InviteSecret, RedeemInviteInput, RedeemInviteResult};
use boss_feature_flags::{
    CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, CLIENT_MERGE_WHEN_READY_FLAG, CLIENT_OWNER_QUESTIONS_FLAG,
    CLIENT_REVIEW_GUIDE_FLAG, CLIENT_WORK_ITEM_DOCUMENT_FLAG, CLIENT_WORK_ITEM_SCREENSHOTS_FLAG,
    COORDINATOR_CHAT_CLEAR_FLAG,
};
use boss_protocol_client::negotiate::{
    ANSWER_OWNER_QUESTIONS_CAPABILITY, CHAT_CLEAR_CAPABILITY, MERGE_WHEN_READY_CAPABILITY, OWNER_QUESTIONS_CAPABILITY,
    REVIEW_GUIDE_CAPABILITY, RUNBOOK_STEP_AGENT_CAPABILITY, RUNBOOKS_CAPABILITY, WORK_ITEM_DOCUMENT_CAPABILITY,
    WORK_ITEM_SCREENSHOTS_CAPABILITY,
};
use boss_protocol_client::{Validate, negotiate, v1::*};
use boss_work_db::RevokePairedClientOutcome;
use boss_work_db::flags::RUNBOOK_SURFACE;
use futures::stream::BoxStream;
use tokio::sync::watch;
use tonic::{Request, Response, Status};

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor, LocalPeerClass};
use crate::coordinator_service::CoordinatorRuntime;
use crate::method_policy::{AuthMode, LocalAccess, MethodPolicy};
use crate::pairing_invite::{self, RemoteEndpoint};
use crate::stream_gate::RemoteStreamGate;

/// Per-operation caller policies for `SessionService`.
pub(crate) const POLICIES: &[MethodPolicy] = &[
    MethodPolicy {
        path: "/boss.client.v1.SessionService/RedeemPairingToken",
        auth_mode: AuthMode::Pairing,
        device_allowed: true,
        local_access: LocalAccess::Denied,
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SessionService/Handshake",
        auth_mode: AuthMode::Handshake,
        device_allowed: true,
        local_access: LocalAccess::AnyNonWorker,
        kill_switch: None,
    },
    MethodPolicy {
        path: "/boss.client.v1.SessionService/CreatePairingInvite",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::OperatorOnly("pairing invites require a local operator"),
        kill_switch: None,
    },
    MethodPolicy::operator_device_rpc("/boss.client.v1.SessionService/ListPairedDevices"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.SessionService/RevokePairedDevice"),
    MethodPolicy {
        path: "/boss.client.v1.SessionService/WatchEngineStatus",
        auth_mode: AuthMode::Standard,
        device_allowed: true,
        local_access: LocalAccess::AnyNonWorker,
        kill_switch: None,
    },
];

#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct Sessions {
    pub auth: ClientAuthInterceptor,
    pub status: watch::Receiver<EngineStatus>,
    pub status_watchers: watch::Sender<usize>,
    pub shutdown: watch::Receiver<bool>,
    pub(crate) endpoint: watch::Receiver<Option<RemoteEndpoint>>,
    pub(crate) coordinator: Option<std::sync::Arc<dyn CoordinatorRuntime>>,
    pub(crate) step_actions: std::sync::Arc<dyn crate::runbook_service::StepActionExecutor>,
}

struct WatcherGuard(watch::Sender<usize>);

impl WatcherGuard {
    fn enter(sender: watch::Sender<usize>) -> Self {
        sender.send_modify(|count| *count += 1);
        Self(sender)
    }
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

pub(crate) fn advertised_server_capabilities(
    flags: &boss_feature_flags::FeatureFlagsStore,
    step_agent_available: bool,
) -> Vec<String> {
    let mut capabilities = Vec::new();
    if flags.is_enabled(CLIENT_REVIEW_GUIDE_FLAG) {
        capabilities.push(REVIEW_GUIDE_CAPABILITY.to_owned());
    }
    if flags.is_enabled(COORDINATOR_CHAT_CLEAR_FLAG) {
        capabilities.push(CHAT_CLEAR_CAPABILITY.to_owned());
    }
    if flags.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG) {
        capabilities.push(MERGE_WHEN_READY_CAPABILITY.to_owned());
    }
    if flags.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG) {
        capabilities.push(WORK_ITEM_SCREENSHOTS_CAPABILITY.to_owned());
    }
    if flags.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG) {
        capabilities.push(OWNER_QUESTIONS_CAPABILITY.to_owned());
    }
    if flags.is_enabled(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG) {
        capabilities.push(ANSWER_OWNER_QUESTIONS_CAPABILITY.to_owned());
    }
    if flags.is_enabled(CLIENT_WORK_ITEM_DOCUMENT_FLAG) {
        capabilities.push(WORK_ITEM_DOCUMENT_CAPABILITY.to_owned());
    }
    if flags.is_enabled(&RUNBOOK_SURFACE) {
        capabilities.push(RUNBOOKS_CAPABILITY.to_owned());
        if step_agent_available {
            capabilities.push(RUNBOOK_STEP_AGENT_CAPABILITY.to_owned());
        }
    }
    capabilities
}

pub fn now_epoch_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

fn internal(error: impl std::fmt::Display) -> Status {
    tracing::error!(%error, "client session storage operation failed");
    Status::internal("client session storage is unavailable")
}

pub(crate) async fn touch_caller(
    store: &boss_client_auth::ClientAuthStore,
    caller: &CallerIdentity,
    version: Option<String>,
) -> Result<(), Box<Status>> {
    if let CallerIdentity::RemotePairedDevice(device) = caller {
        let store = store.clone();
        let id = device.device_id.clone();
        let active = tokio::task::spawn_blocking(move || store.touch_last_seen(&id, now_epoch_s(), version.as_deref()))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        if !active {
            return Err(Status::unauthenticated("device revoked").into());
        }
    }
    Ok(())
}

impl Sessions {
    async fn touch(&self, caller: &CallerIdentity, version: Option<String>) -> Result<(), Box<Status>> {
        touch_caller(&self.auth.store, caller, version).await
    }
}

#[tonic::async_trait]
impl session_service_server::SessionService for Sessions {
    async fn redeem_pairing_token(
        &self,
        mut request: Request<RedeemPairingTokenRequest>,
    ) -> Result<Response<RedeemPairingTokenResponse>, Status> {
        self.auth.authorize(&mut request, true, false).map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let input = request.into_inner();
        let secret = InviteSecret::decode(&input.pairing_token)
            .ok_or_else(|| Status::unauthenticated("invalid pairing token"))?;
        let store = self.auth.store.clone();
        let result = tokio::task::spawn_blocking(move || {
            store.redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(secret)
                    .device_name(input.device_name)
                    .platform(input.client_platform)
                    .client_version(input.client_version)
                    .build(),
                now_epoch_s(),
            )
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        match result {
            RedeemInviteResult::Redeemed { device, bearer_token } => {
                tracing::info!(device_id = %device.device_id, "client_device_paired");
                Ok(Response::new(RedeemPairingTokenResponse {
                    device_id: device.device_id,
                    bearer_token: bearer_token.as_str().to_owned(),
                }))
            }
            RedeemInviteResult::Rejected {
                locked_out_invite_ids, ..
            } => {
                for id in locked_out_invite_ids {
                    tracing::warn!(invite_id = %id, "client_pairing_lockout");
                }
                Err(Status::unauthenticated("pairing token is invalid or no longer active"))
            }
        }
    }

    async fn handshake(&self, mut request: Request<HandshakeRequest>) -> Result<Response<HandshakeResponse>, Status> {
        let caller = self.auth.authorize(&mut request, false, true).map_err(|error| *error)?;
        let capabilities = advertised_server_capabilities(&self.auth.flags, self.step_actions.is_available());
        let result = negotiate::handshake(request.get_ref(), &self.status.borrow().engine_version, &capabilities)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let version = match &result.outcome {
            Some(handshake_response::Outcome::Accepted(_)) => Some(request.get_ref().client_version.clone()),
            _ => None,
        };
        self.touch(&caller, version).await.map_err(|error| *error)?;
        Ok(Response::new(result))
    }

    async fn create_pairing_invite(
        &self,
        mut request: Request<CreatePairingInviteRequest>,
    ) -> Result<Response<CreatePairingInviteResponse>, Status> {
        let caller = self
            .auth
            .authorize(&mut request, false, false)
            .map_err(|error| *error)?;
        // Narrower than `require_operator`: a paired device must not be able
        // to enroll further devices.
        if !matches!(
            caller,
            CallerIdentity::LocalUnix {
                peer_class: LocalPeerClass::Operator,
                ..
            }
        ) {
            return Err(Status::permission_denied("pairing invites require a local operator"));
        }
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        self.auth.network_watch().map_err(|_| {
            Status::failed_precondition("the client_network_api feature flag is off; enable it before pairing")
        })?;
        let Some(endpoint) = self.endpoint.borrow().clone() else {
            return Err(Status::failed_precondition(
                "the engine has no remote listener; set client_api.listen, check Tailscale, and restart the engine",
            ));
        };
        let store = self.auth.store.clone();
        let name = request.into_inner().name;
        let response = tokio::task::spawn_blocking(move || pairing_invite::create(&store, &endpoint, &name))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        Ok(Response::new(response))
    }

    async fn list_paired_devices(
        &self,
        mut request: Request<ListPairedDevicesRequest>,
    ) -> Result<Response<ListPairedDevicesResponse>, Status> {
        let caller = self
            .auth
            .authorize(&mut request, false, false)
            .map_err(|error| *error)?;
        caller.require_operator().map_err(|error| *error)?;
        self.touch(&caller, None).await.map_err(|error| *error)?;
        let store = self.auth.store.clone();
        let devices = tokio::task::spawn_blocking(move || store.list_devices(true))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let millis = |seconds: i64| u64::try_from(seconds).unwrap_or_default().saturating_mul(1000);
        Ok(Response::new(ListPairedDevicesResponse {
            devices: devices
                .into_iter()
                .map(|device| PairedDevice {
                    device_id: device.device_id,
                    name: device.device_name,
                    client_platform: device.platform,
                    last_client_version: device.last_client_version.unwrap_or_default(),
                    paired_at_ms: millis(device.created_at),
                    last_seen_at_ms: device.last_seen_at.map(millis),
                    revoked_at_ms: device.revoked_at.map(millis),
                })
                .collect(),
        }))
    }

    async fn revoke_paired_device(
        &self,
        mut request: Request<RevokePairedDeviceRequest>,
    ) -> Result<Response<Empty>, Status> {
        let caller = self
            .auth
            .authorize(&mut request, false, false)
            .map_err(|error| *error)?;
        caller.require_operator().map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        self.touch(&caller, None).await.map_err(|error| *error)?;
        let store = self.auth.store.clone();
        let id = request.into_inner().device_id;
        let log_id = id.clone();
        let result = tokio::task::spawn_blocking(move || store.revoke_device(&id, now_epoch_s()))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        if result == RevokePairedClientOutcome::NotFound {
            return Err(Status::not_found("device not found"));
        }
        if result == RevokePairedClientOutcome::Revoked
            && let Some(runtime) = &self.coordinator
        {
            crate::coordinator_service::stop_revoked_device(runtime, &log_id).await;
        }
        tracing::info!(device_id = %log_id, "client_device_revoked");
        Ok(Response::new(Empty {}))
    }

    type WatchEngineStatusStream = BoxStream<'static, Result<EngineStatus, Status>>;

    async fn watch_engine_status(
        &self,
        mut request: Request<WatchEngineStatusRequest>,
    ) -> Result<Response<Self::WatchEngineStatusStream>, Status> {
        let caller = self
            .auth
            .authorize(&mut request, false, false)
            .map_err(|error| *error)?;
        let mut gate = RemoteStreamGate::open(&self.auth, caller.clone()).map_err(|error| *error)?;
        self.touch(&caller, None).await.map_err(|error| *error)?;
        let mut status = self.status.clone();
        let mut shutdown = self.shutdown.clone();
        let watcher_guard = WatcherGuard::enter(self.status_watchers.clone());
        let stream = async_stream::try_stream! {
            let _watcher_guard = watcher_guard;
            let mut first = true;
            loop {
                if *shutdown.borrow() { break; }
                gate.check().map_err(|error| *error)?;
                if first || status.has_changed().unwrap_or(false) {
                    first = false;
                    let snapshot = status.borrow_and_update().clone();
                    yield snapshot;
                    continue;
                }
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => break,
                    _ = gate.interrupted() => {},
                    changed = status.changed() => { if changed.is_err() { break; } first = true; },
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }
}
