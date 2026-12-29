//! Revocation and kill-switch enforcement shared by the long-lived streams.

use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::sync::watch;
use tonic::Status;

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor};

/// The conditions under which an open stream must stop serving its caller: a
/// paired device is revoked, or `client_network_api` is turned off (or cycled)
/// after the stream was opened. Local callers are never interrupted.
#[derive(Clone)]
pub(crate) struct RemoteStreamGate {
    caller: CallerIdentity,
    network: Option<watch::Receiver<(bool, u64)>>,
    generation: Option<u64>,
}

impl RemoteStreamGate {
    /// Capture the network generation the stream is opened under.
    pub(crate) fn open(auth: &ClientAuthInterceptor, caller: CallerIdentity) -> Result<Self, Box<Status>> {
        let network = if matches!(caller, CallerIdentity::RemotePairedDevice(_)) {
            Some(auth.network_watch()?)
        } else {
            None
        };
        let generation = network.as_ref().map(|rx| rx.borrow().1);
        Ok(Self {
            caller,
            network,
            generation,
        })
    }

    /// Fail with the stream's terminal status if the caller lost access. Call
    /// before yielding each frame.
    pub(crate) fn check(&self) -> Result<(), Box<Status>> {
        if let Some(rx) = &self.network {
            let current = *rx.borrow();
            if !current.0 || Some(current.1) != self.generation {
                return Err(Status::unavailable("remote client API disabled").into());
            }
        }
        if let CallerIdentity::RemotePairedDevice(device) = &self.caller
            && (*device.revocation_rx.borrow() || device.revocation_rx.has_changed().is_err())
        {
            return Err(Status::unauthenticated("device revoked").into());
        }
        Ok(())
    }

    /// Resolve when [`Self::check`] may have started failing, so an idle stream
    /// wakes up to re-check. Never resolves for local callers.
    pub(crate) async fn interrupted(&mut self) {
        let Self { caller, network, .. } = self;
        let network_changed = async {
            match network {
                Some(rx) => {
                    let _ = rx.changed().await;
                }
                None => std::future::pending().await,
            }
        };
        let revocation_changed = async {
            match caller {
                CallerIdentity::RemotePairedDevice(device) => {
                    let mut rx = device.revocation_rx.clone();
                    let _ = rx.changed().await;
                }
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = network_changed => {}
            _ = revocation_changed => {}
        }
    }
}

/// Replay finite catch-up frames with backpressure, re-checking access before
/// each one so a long replay cannot outlive the caller's access.
pub(crate) fn gated_replay<T: Send + 'static>(
    frames: Vec<T>,
    gate: RemoteStreamGate,
    shutdown: watch::Receiver<bool>,
) -> BoxStream<'static, Result<T, Status>> {
    async_stream::try_stream! {
        for frame in frames {
            if *shutdown.borrow() {
                break;
            }
            gate.check().map_err(|error| *error)?;
            yield frame;
        }
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use boss_client_auth::{ClientAuthStore, RedeemInviteInput, RedeemInviteResult};
    use boss_feature_flags::{CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
    use tonic::Code;

    use super::*;

    fn remote_gate() -> (tempfile::TempDir, ClientAuthInterceptor, String, RemoteStreamGate) {
        let (directory, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db).unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(directory.path().join("flags.toml")));
        let auth = ClientAuthInterceptor {
            store,
            flags,
            local_admission: None,
        };
        let invite = auth.store.create_invite("Phone", 1_000).unwrap();
        let input = RedeemInviteInput::builder()
            .invite_secret(invite.secret)
            .device_name("Phone")
            .platform("ios")
            .client_version("1")
            .build();
        let RedeemInviteResult::Redeemed { device, bearer_token } = auth.store.redeem_invite(&input, 1_000).unwrap()
        else {
            panic!("invite must redeem");
        };
        let verified = auth
            .store
            .verify_authorization_header(&format!("Bearer {}", bearer_token.as_str()))
            .unwrap();
        let gate = RemoteStreamGate::open(&auth, CallerIdentity::RemotePairedDevice(verified)).unwrap();
        (directory, auth, device.device_id, gate)
    }

    async fn replay_code_after(interrupt: impl FnOnce(&ClientAuthInterceptor, &str)) -> Code {
        let (_directory, auth, device_id, gate) = remote_gate();
        let (_shutdown_tx, shutdown) = watch::channel(false);
        let mut replay = gated_replay(vec![1, 2, 3], gate, shutdown);
        assert_eq!(replay.next().await.unwrap().unwrap(), 1);
        interrupt(&auth, &device_id);
        let code = replay.next().await.unwrap().unwrap_err().code();
        assert!(replay.next().await.is_none());
        code
    }

    #[tokio::test]
    async fn replay_stops_when_the_device_is_revoked() {
        let code = replay_code_after(|auth, device_id| {
            auth.store.revoke_device(device_id, 2_000).unwrap();
        })
        .await;
        assert_eq!(code, Code::Unauthenticated);
    }

    #[tokio::test]
    async fn replay_stops_when_the_network_api_is_disabled() {
        let code = replay_code_after(|auth, _| {
            auth.flags.set(CLIENT_NETWORK_API_FLAG, false).unwrap();
        })
        .await;
        assert_eq!(code, Code::Unavailable);
    }
}
