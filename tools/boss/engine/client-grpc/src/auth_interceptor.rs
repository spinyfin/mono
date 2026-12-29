//! Shared request authentication; transport identity never comes from metadata.

use std::sync::Arc;

use boss_client_auth::{ClientAuthStore, VerifiedDevice};
use boss_engine_utils::host::UnixPeerCred;
use boss_feature_flags::{CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
use boss_protocol_client::Validate;
use boss_protocol_client::negotiate::{WIRE_EPOCH, WIRE_EPOCH_METADATA};
use tokio::sync::watch;
use tonic::codegen::http::HeaderMap;
use tonic::{Request, Status};

use crate::method_policy::LocalOperationAdmission;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalPeerClass {
    Operator,
    Coordinator,
    Worker,
}

#[derive(Debug, Clone)]
pub enum TransportIdentity {
    LocalUnix {
        credentials: UnixPeerCred,
        peer_class: LocalPeerClass,
    },
    RemoteTls,
}

#[derive(Debug, Clone)]
pub enum CallerIdentity {
    LocalUnix {
        credentials: UnixPeerCred,
        peer_class: LocalPeerClass,
    },
    RemotePairedDevice(VerifiedDevice),
    Pairing,
}

#[derive(Clone)]
pub struct ClientAuthInterceptor {
    pub store: ClientAuthStore,
    pub flags: Arc<FeatureFlagsStore>,
    pub local_admission: Option<Arc<dyn LocalOperationAdmission>>,
}

impl ClientAuthInterceptor {
    /// Authenticate transport identity, bearer token (for remote callers), and
    /// wire epoch from HTTP headers. Shared by the router's method-policy layer
    /// and direct handler checks.
    pub(crate) fn authorize_parts(
        &self,
        headers: &HeaderMap,
        transport: Option<&TransportIdentity>,
        pairing: bool,
        handshake: bool,
    ) -> Result<CallerIdentity, Box<Status>> {
        let caller = match transport {
            Some(TransportIdentity::LocalUnix {
                credentials,
                peer_class,
            }) => {
                if credentials.pid.is_none() || *peer_class == LocalPeerClass::Worker {
                    return Err(Status::permission_denied("local workers cannot use the client API").into());
                }
                if pairing {
                    return Err(Status::permission_denied("pairing redemption requires TLS").into());
                }
                CallerIdentity::LocalUnix {
                    credentials: *credentials,
                    peer_class: *peer_class,
                }
            }
            Some(TransportIdentity::RemoteTls) => {
                if !self.flags.is_enabled(CLIENT_NETWORK_API_FLAG) {
                    return Err(Status::unavailable("remote client API is disabled").into());
                }
                if pairing {
                    CallerIdentity::Pairing
                } else {
                    let device = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|header| self.store.verify_authorization_header(header))
                        .ok_or_else(|| Status::unauthenticated("valid device bearer token required"))?;
                    CallerIdentity::RemotePairedDevice(device)
                }
            }
            None => return Err(Status::unauthenticated("missing transport identity").into()),
        };
        if !pairing
            && !handshake
            && headers
                .get(WIRE_EPOCH_METADATA)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u32>().ok())
                != Some(WIRE_EPOCH)
        {
            return Err(Status::failed_precondition("negotiate and send x-boss-wire-epoch").into());
        }
        Ok(caller)
    }

    /// Called at every RPC entry, before request data or database access.
    /// Reuses the [`CallerIdentity`] inserted by the router's method-policy
    /// layer when present so bearer tokens are verified once per call.
    pub fn authorize<T>(
        &self,
        request: &mut Request<T>,
        pairing: bool,
        handshake: bool,
    ) -> Result<CallerIdentity, Box<Status>> {
        if let Some(caller) = request.extensions().get::<CallerIdentity>() {
            return Ok(caller.clone());
        }
        let headers = request.metadata().clone().into_headers();
        let transport = request.extensions().get::<TransportIdentity>();
        let caller = self.authorize_parts(&headers, transport, pairing, handshake)?;
        request.extensions_mut().insert(caller.clone());
        Ok(caller)
    }

    /// Entry check for operator RPCs: authenticate, require operator access,
    /// validate the request and, for remote callers, require the network API.
    pub fn authorize_operator<T: Validate>(&self, request: &mut Request<T>) -> Result<CallerIdentity, Box<Status>> {
        let caller = self.authorize(request, false, false)?;
        caller.require_operator()?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if matches!(caller, CallerIdentity::RemotePairedDevice(_)) {
            self.network_watch()?;
        }
        Ok(caller)
    }

    pub fn network_watch(&self) -> Result<watch::Receiver<(bool, u64)>, Box<Status>> {
        let receiver = self
            .flags
            .subscribe(CLIENT_NETWORK_API_FLAG)
            .ok_or_else(|| Status::unavailable("network flag is unavailable"))?;
        if !receiver.borrow().0 {
            return Err(Status::unavailable("remote client API is disabled").into());
        }
        Ok(receiver)
    }
}

impl CallerIdentity {
    pub fn require_operator(&self) -> Result<(), Box<Status>> {
        match self {
            Self::LocalUnix {
                peer_class: LocalPeerClass::Operator,
                ..
            }
            | Self::RemotePairedDevice(_) => Ok(()),
            _ => Err(Status::permission_denied("operator access required").into()),
        }
    }
}
