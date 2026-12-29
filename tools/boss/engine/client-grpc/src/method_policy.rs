//! Per-operation caller policy enforced ahead of every gRPC handler.
//!
//! Each service declares a `POLICIES` slice next to its handlers; the router
//! composes them into one [`MethodPolicyTable`] and applies it via
//! [`MethodPolicyLayer`]. A path with no policy entry is refused for remote
//! callers and workers, so a handler registered without a policy is never
//! exposed to them. Other local callers reach tonic, so an older engine still
//! replies `UNIMPLEMENTED` to a method it does not serve.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use boss_protocol::CoordinatorAccess;
use tonic::body::BoxBody;
use tonic::codegen::http::{Request as HttpRequest, Response as HttpResponse};
use tonic::metadata::MetadataValue;
use tonic::{Code, Request, Status};
use tower::{Layer, Service};

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor, LocalPeerClass, TransportIdentity};
use crate::{board_service, coordinator_service, session_service};

/// Response trailer attached when a covered RPC is disabled by a kill switch.
pub use boss_protocol_client::DISABLED_FLAG_TRAILER;

/// Authentication and wire-epoch rules for a method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    /// Authenticated call requiring `x-boss-wire-epoch`.
    Standard,
    /// Unauthenticated TLS-only pairing token redemption.
    Pairing,
    /// Wire-epoch negotiation handshake (skips the epoch header check).
    Handshake,
}

/// Access rule for authenticated local Unix callers (workers and progression
/// sessions are always refused before this rule is consulted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAccess {
    /// Local operator only, carrying the permission-denied message returned to
    /// other local callers (remote paired devices are governed separately by
    /// `MethodPolicy::device_allowed`).
    OperatorOnly(&'static str),
    /// Any non-worker local caller (existing `Handshake` / `WatchEngineStatus`).
    AnyNonWorker,
    /// Delegated to [`LocalOperationAdmission`] using the caller's kernel pid.
    CoordinatorPolicy { access: CoordinatorAccess, is_read: bool },
    /// Delegated to the handler's own `FrontendRequest` admission check.
    HandlerAdmitsRequest,
    /// Refused on local Unix sockets (pairing redemption requires TLS).
    Denied,
}

/// Caller and kill-switch policy for one gRPC method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodPolicy {
    /// Full gRPC path, e.g. `"/boss.client.v1.WorkCatalogService/GetProjectPlan"`.
    pub path: &'static str,
    pub auth_mode: AuthMode,
    /// Paired remote devices are denied unless this is explicitly `true`.
    pub device_allowed: bool,
    pub local_access: LocalAccess,
    /// Optional feature flag checked after caller refusals and before the handler.
    pub kill_switch: Option<&'static str>,
}

impl MethodPolicy {
    pub const fn operator_device_rpc(path: &'static str) -> Self {
        Self {
            path,
            auth_mode: AuthMode::Standard,
            device_allowed: true,
            local_access: LocalAccess::OperatorOnly("operator access required"),
            kill_switch: None,
        }
    }
}

/// Admission callback for local callers on operator operations without a
/// `FrontendRequest`. Implemented by `engine/app` over the same admission
/// logic as the legacy frontend socket.
pub trait LocalOperationAdmission: Send + Sync {
    fn admit(&self, peer_pid: Option<i32>, verb: &str, access: CoordinatorAccess, is_read: bool) -> Result<(), String>;
}

/// Hook for registering operator gRPC services on the shared router without
/// making `client-grpc` depend on `client-operator`.
pub trait ExtraServices: Send + Sync {
    fn policies(&self) -> Vec<MethodPolicy>;
    fn register(&self, builder: &mut tonic::service::RoutesBuilder, max_frame_bytes: Option<usize>);
}

/// Policies for all services owned by `client-grpc`.
pub fn core_policies() -> Vec<MethodPolicy> {
    let mut policies = Vec::new();
    policies.extend_from_slice(session_service::POLICIES);
    policies.extend_from_slice(coordinator_service::POLICIES);
    policies.extend_from_slice(board_service::POLICIES);
    policies
}

/// Composed lookup table mapping full gRPC paths to their [`MethodPolicy`].
#[derive(Clone, Default)]
pub struct MethodPolicyTable {
    by_path: Arc<HashMap<&'static str, MethodPolicy>>,
}

impl MethodPolicyTable {
    pub fn from_policies(policies: impl IntoIterator<Item = MethodPolicy>) -> Self {
        let mut by_path = HashMap::new();
        for policy in policies {
            let previous = by_path.insert(policy.path, policy);
            assert!(previous.is_none(), "duplicate method policy for {}", policy.path);
        }
        Self {
            by_path: Arc::new(by_path),
        }
    }

    pub fn get(&self, path: &str) -> Option<&MethodPolicy> {
        self.by_path.get(path)
    }

    pub fn len(&self) -> usize {
        self.by_path.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }
}

/// Build the `FAILED_PRECONDITION` status returned when a method's kill switch
/// is off, attaching the flag name in the [`DISABLED_FLAG_TRAILER`] trailer.
pub fn disabled_by_flag_status(flag: &str) -> Status {
    let mut status = Status::new(
        Code::FailedPrecondition,
        format!("operation disabled because feature flag `{flag}` is off"),
    );
    if let Ok(value) = MetadataValue::try_from(flag) {
        status.metadata_mut().insert(DISABLED_FLAG_TRAILER, value);
    }
    status
}

/// Enforce `policy` against transport identity, caller class, wire epoch, and
/// kill switch, returning the authenticated [`CallerIdentity`] on success.
pub fn enforce_policy(
    auth: &ClientAuthInterceptor,
    policy: &MethodPolicy,
    headers: &tonic::codegen::http::HeaderMap,
    transport: Option<&TransportIdentity>,
) -> Result<CallerIdentity, Box<Status>> {
    let pairing = policy.auth_mode == AuthMode::Pairing;
    let handshake = policy.auth_mode == AuthMode::Handshake;
    let caller = auth.authorize_parts(headers, transport, pairing, handshake)?;

    // Remote paired devices are refused unless the operation is explicitly
    // marked device-allowed. Checked before kill switches so a disabled flag
    // never bypasses or obscures authorization.
    match &caller {
        CallerIdentity::RemotePairedDevice(_) | CallerIdentity::Pairing => {
            if !policy.device_allowed {
                return Err(Status::permission_denied("this operation is not available to paired devices").into());
            }
        }
        CallerIdentity::LocalUnix {
            credentials,
            peer_class,
        } => match policy.local_access {
            LocalAccess::OperatorOnly(message) => {
                if *peer_class != LocalPeerClass::Operator {
                    return Err(Status::permission_denied(message).into());
                }
            }
            LocalAccess::AnyNonWorker => {}
            LocalAccess::CoordinatorPolicy { access, is_read } => {
                let admission = auth
                    .local_admission
                    .as_ref()
                    .ok_or_else(|| Status::permission_denied("local admission policy is unavailable"))?;
                let verb = policy.path.rsplit('/').next().unwrap_or(policy.path);
                if let Err(reason) = admission.admit(credentials.pid, verb, access, is_read) {
                    return Err(Status::permission_denied(reason).into());
                }
            }
            LocalAccess::HandlerAdmitsRequest => {}
            LocalAccess::Denied => {
                return Err(Status::permission_denied("pairing redemption requires TLS").into());
            }
        },
    }

    if let Some(flag) = policy.kill_switch
        && !auth.flags.is_enabled(flag)
    {
        return Err(disabled_by_flag_status(flag).into());
    }

    Ok(caller)
}

/// Caller check for a path the policy table does not list. It fails closed:
/// workers, unauthenticated callers and paired devices are all refused, leaving
/// only local non-worker callers to reach the router.
fn enforce_unlisted(
    auth: &ClientAuthInterceptor,
    headers: &tonic::codegen::http::HeaderMap,
    transport: Option<&TransportIdentity>,
) -> Result<(), Box<Status>> {
    // Skip the wire-epoch check: it must not mask `UNIMPLEMENTED`.
    match auth.authorize_parts(headers, transport, false, true)? {
        CallerIdentity::LocalUnix { .. } => Ok(()),
        CallerIdentity::RemotePairedDevice(_) | CallerIdentity::Pairing => {
            Err(Status::permission_denied("this operation is not available to paired devices").into())
        }
    }
}

/// Tower layer wrapping the tonic router so every RPC is checked before
/// entering its service handler.
#[derive(Clone)]
pub(crate) struct MethodPolicyLayer {
    pub auth: ClientAuthInterceptor,
    pub table: MethodPolicyTable,
}

impl<S> Layer<S> for MethodPolicyLayer {
    type Service = MethodPolicyService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        MethodPolicyService {
            inner,
            auth: self.auth.clone(),
            table: self.table.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct MethodPolicyService<S> {
    inner: S,
    auth: ClientAuthInterceptor,
    table: MethodPolicyTable,
}

impl<S, ReqBody> Service<HttpRequest<ReqBody>> for MethodPolicyService<S>
where
    S: Service<HttpRequest<ReqBody>, Response = HttpResponse<BoxBody>> + Clone + Send + 'static,
    S::Error: Send + 'static,
    S::Future: Send + 'static,
    ReqBody: Send + 'static,
{
    type Response = HttpResponse<BoxBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: HttpRequest<ReqBody>) -> Self::Future {
        let transport = req.extensions().get::<TransportIdentity>();
        let checked = match self.table.get(req.uri().path()) {
            Some(policy) => enforce_policy(&self.auth, policy, req.headers(), transport).map(Some),
            None => enforce_unlisted(&self.auth, req.headers(), transport).map(|()| None),
        };
        match checked {
            Ok(Some(caller)) => {
                req.extensions_mut().insert(caller);
            }
            Ok(None) => {}
            Err(status) => {
                let response = status.into_http();
                return Box::pin(std::future::ready(Ok(response)));
            }
        }
        let mut inner = self.inner.clone();
        Box::pin(async move { inner.call(req).await })
    }
}

/// Helper for tests that check `enforce_policy` directly via `tonic::Request`.
pub fn authorize_request_with_policy<T>(
    auth: &ClientAuthInterceptor,
    policy: &MethodPolicy,
    request: &mut Request<T>,
) -> Result<CallerIdentity, Box<Status>> {
    let headers = request.metadata().clone().into_headers();
    let transport = request.extensions().get::<TransportIdentity>();
    let caller = enforce_policy(auth, policy, &headers, transport)?;
    request.extensions_mut().insert(caller.clone());
    Ok(caller)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use boss_client_auth::{ClientAuthStore, RedeemInviteInput, RedeemInviteResult};
    use boss_feature_flags::{CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
    use tower::ServiceExt as _;

    use super::*;
    use boss_engine_utils::host::UnixPeerCred;

    fn local(peer_class: LocalPeerClass) -> TransportIdentity {
        TransportIdentity::LocalUnix {
            credentials: UnixPeerCred { pid: Some(1), uid: 1 },
            peer_class,
        }
    }

    /// Send one call for a method that has a handler but no policy, returning
    /// the gRPC status (`None` when the handler answered) and whether the
    /// handler was entered.
    async fn call_unlisted(
        auth: &ClientAuthInterceptor,
        transport: TransportIdentity,
        bearer: Option<&str>,
    ) -> (Option<Code>, bool) {
        let entered = Arc::new(AtomicUsize::new(0));
        let seen = entered.clone();
        let handler = tower::service_fn(move |_: HttpRequest<()>| {
            seen.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok::<_, std::convert::Infallible>(HttpResponse::new(
                tonic::body::empty_body(),
            )))
        });
        let service = MethodPolicyLayer {
            auth: auth.clone(),
            table: MethodPolicyTable::default(),
        }
        .layer(handler);
        let mut request = HttpRequest::builder().uri("/boss.client.v1.NewService/NoPolicy");
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let mut request = request.body(()).unwrap();
        request.extensions_mut().insert(transport);
        let response = service.oneshot(request).await.unwrap();
        let code = Status::from_header_map(response.headers()).map(|status| status.code());
        (code, entered.load(Ordering::SeqCst) != 0)
    }

    #[tokio::test]
    async fn a_handler_without_a_policy_is_closed_to_remote_and_worker_callers() {
        let (directory, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db).unwrap();
        let invite = store.create_invite("Phone", 1_000).unwrap();
        let redeemed = store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(invite.secret)
                    .device_name("Phone")
                    .platform("ios")
                    .build(),
                1_001,
            )
            .unwrap();
        let RedeemInviteResult::Redeemed { bearer_token, .. } = redeemed else {
            panic!("pairing failed");
        };
        let flags = Arc::new(FeatureFlagsStore::new(directory.path().join("flags.toml")));
        flags.set(CLIENT_NETWORK_API_FLAG, true).unwrap();
        let auth = ClientAuthInterceptor {
            store,
            flags,
            local_admission: None,
        };

        let token = bearer_token.as_str();
        assert_eq!(
            call_unlisted(&auth, TransportIdentity::RemoteTls, Some(token)).await,
            (Some(Code::PermissionDenied), false),
        );
        assert_eq!(
            call_unlisted(&auth, TransportIdentity::RemoteTls, None).await,
            (Some(Code::Unauthenticated), false),
        );
        assert_eq!(
            call_unlisted(&auth, local(LocalPeerClass::Worker), None).await,
            (Some(Code::PermissionDenied), false),
        );
        assert_eq!(
            call_unlisted(&auth, local(LocalPeerClass::Operator), None).await,
            (None, true),
        );
    }
}
