//! Building the `boss-pair://v1` URI a new device scans.

use std::net::SocketAddr;

use anyhow::Result;
use boss_client_auth::{ClientAuthStore, ClientTlsIdentity, PairingUri};
use boss_protocol_client::v1::CreatePairingInviteResponse;

use crate::session_service::now_epoch_s;

/// Where paired devices dial the bound remote listener, and what they trust.
#[derive(Debug, Clone)]
pub(crate) struct RemoteEndpoint {
    authority: String,
    ca_der: Option<Vec<u8>>,
}

impl RemoteEndpoint {
    pub(crate) fn new(bound: SocketAddr, identity: &ClientTlsIdentity) -> Self {
        // Without a pinned CA the client validates with system trust, so it has
        // to dial the name on the certificate rather than the bound IP.
        let authority = match identity.ca_cert_der {
            None => identity.leaf_dns_name().map(|name| format!("{name}:{}", bound.port())),
            Some(_) => None,
        };
        Self {
            authority: authority.unwrap_or_else(|| bound.to_string()),
            ca_der: identity.ca_cert_der.clone(),
        }
    }
}

pub(crate) fn create(
    store: &ClientAuthStore,
    endpoint: &RemoteEndpoint,
    name: &str,
) -> Result<CreatePairingInviteResponse> {
    let invite = store.create_invite(name, now_epoch_s())?;
    let pairing_uri = PairingUri {
        endpoint: endpoint.authority.clone(),
        ca_der: endpoint.ca_der.clone(),
        invite_secret: invite.secret,
        engine_name: boss_engine_utils::host::host_name(),
    }
    .encode()?;
    tracing::info!(invite_id = %invite.invite_id, "client_pairing_invite_created");
    Ok(CreatePairingInviteResponse {
        pairing_uri,
        expires_at_ms: u64::try_from(invite.expires_at)
            .unwrap_or_default()
            .saturating_mul(1000),
    })
}
