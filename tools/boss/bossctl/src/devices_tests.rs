use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use boss_client::RetryPolicy;
use boss_protocol_client::negotiate::{WIRE_EPOCH, WIRE_EPOCH_METADATA};
use boss_protocol_client::v1::session_service_server::{SessionService, SessionServiceServer};
use boss_protocol_client::v1::{
    CreatePairingInviteResponse, Empty, EngineStatus, HandshakeRequest, HandshakeResponse, ListPairedDevicesResponse,
    RedeemPairingTokenRequest, RedeemPairingTokenResponse, WatchEngineStatusRequest,
};
use clap::Parser;
use prost_types::method_options::IdempotencyLevel;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Code, Request, Response, Status};

use super::*;
use crate::api_client::{ApiClient, PermissionHint, invoke_with_policy};
use crate::{Cli, Command};

fn test_retry(max_wait: Duration) -> RetryPolicy {
    RetryPolicy::default()
        .with_max_wait(max_wait)
        .with_delays(Duration::from_millis(5), Duration::from_millis(20))
        .with_notices(boss_client::NoticeSink::silent())
}

/// A session service that is busy for its first `busy` calls and records what
/// it was asked to do.
#[derive(Default)]
struct FakeSessions {
    busy: AtomicU32,
    revoked: std::sync::Arc<Mutex<Vec<String>>>,
}

impl FakeSessions {
    fn admit<T>(&self, request: &Request<T>) -> Result<(), Box<Status>> {
        let epoch = request.metadata().get(WIRE_EPOCH_METADATA);
        if epoch.and_then(|value| value.to_str().ok()) != Some(&WIRE_EPOCH.to_string()) {
            return Err(Box::new(Status::failed_precondition("missing wire epoch")));
        }
        if self
            .busy
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
            .is_ok()
        {
            return Err(Box::new(Status::resource_exhausted("busy")));
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl SessionService for FakeSessions {
    async fn create_pairing_invite(
        &self,
        request: Request<CreatePairingInviteRequest>,
    ) -> Result<Response<CreatePairingInviteResponse>, Status> {
        self.admit(&request).map_err(|status| *status)?;
        Ok(Response::new(CreatePairingInviteResponse {
            pairing_uri: format!("boss-pair://v1?for={}", request.into_inner().name),
            expires_at_ms: 1_700_000_000_000,
        }))
    }

    async fn list_paired_devices(
        &self,
        request: Request<ListPairedDevicesRequest>,
    ) -> Result<Response<ListPairedDevicesResponse>, Status> {
        self.admit(&request).map_err(|status| *status)?;
        Ok(Response::new(ListPairedDevicesResponse {
            devices: vec![PairedDevice {
                device_id: "dev-1".to_owned(),
                name: "phone\x1b[2J".to_owned(),
                client_platform: "ios".to_owned(),
                last_client_version: "1.2.3".to_owned(),
                paired_at_ms: 1_700_000_000_000,
                last_seen_at_ms: None,
                revoked_at_ms: None,
            }],
        }))
    }

    async fn revoke_paired_device(
        &self,
        request: Request<RevokePairedDeviceRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.admit(&request).map_err(|status| *status)?;
        let device_id = request.into_inner().device_id;
        if device_id != "dev-1" {
            return Err(Status::not_found("no such device"));
        }
        self.revoked.lock().unwrap().push(device_id);
        Ok(Response::new(Empty {}))
    }

    async fn redeem_pairing_token(
        &self,
        _: Request<RedeemPairingTokenRequest>,
    ) -> Result<Response<RedeemPairingTokenResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn handshake(&self, _: Request<HandshakeRequest>) -> Result<Response<HandshakeResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    type WatchEngineStatusStream = tonic::codegen::BoxStream<EngineStatus>;

    async fn watch_engine_status(
        &self,
        _: Request<WatchEngineStatusRequest>,
    ) -> Result<Response<Self::WatchEngineStatusStream>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

/// Serve `fake` on a Unix socket and return an [`ApiClient`] dialing it. The
/// directory must outlive the client.
fn serve(fake: FakeSessions, retry: RetryPolicy) -> (tempfile::TempDir, ApiClient) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("e.grpc.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(SessionServiceServer::new(fake))
            .serve_with_incoming(UnixListenerStream::new(listener)),
    );
    (
        dir,
        ApiClient::for_grpc_socket(socket, retry, PermissionHint::OperatorOnly),
    )
}

fn busy(calls: u32) -> FakeSessions {
    FakeSessions {
        busy: AtomicU32::new(calls),
        ..FakeSessions::default()
    }
}

#[tokio::test]
async fn pair_retries_a_busy_engine_and_prints_the_uri() {
    let (_dir, api) = serve(busy(2), test_retry(Duration::from_secs(2)));
    let output = pair(&api, "phone", false, false).await.unwrap();
    assert!(output.contains("\nboss-pair://v1?for=phone\n"), "{output}");
    assert!(output.contains('█'), "expected a QR code: {output}");
    assert!(!output.contains('\x1b'), "no colour codes off a terminal: {output}");

    let json: serde_json::Value = serde_json::from_str(&pair(&api, "tablet", true, false).await.unwrap()).unwrap();
    assert_eq!(json["pairing_uri"], "boss-pair://v1?for=tablet");
    assert_eq!(json["expires_at_ms"], 1_700_000_000_000_u64);
}

#[tokio::test]
async fn a_single_attempt_reports_a_busy_engine() {
    let (_dir, api) = serve(busy(1), RetryPolicy::disabled());
    let error = list(&api, false).await.unwrap_err().to_string();
    assert!(error.contains("ResourceExhausted"), "{error}");
}

#[tokio::test]
async fn list_shows_versions_and_escapes_device_supplied_text() {
    let (_dir, api) = serve(FakeSessions::default(), RetryPolicy::disabled());
    let output = list(&api, false).await.unwrap();
    assert!(output.starts_with("dev-1  phone"), "{output}");
    assert!(output.contains("(ios 1.2.3)  active"), "{output}");
    assert!(output.contains("last seen never"), "{output}");
    assert!(!output.contains('\x1b'), "{output}");
}

#[tokio::test]
async fn revoke_reaches_the_engine_and_reports_an_unknown_device() {
    let fake = FakeSessions::default();
    let revoked = fake.revoked.clone();
    let (_dir, api) = serve(fake, RetryPolicy::disabled());
    assert_eq!(revoke(&api, "dev-1", false).await.unwrap(), "Revoked dev-1.");
    assert_eq!(*revoked.lock().unwrap(), ["dev-1"]);
    let error = revoke(&api, "dev-2", false).await.unwrap_err().to_string();
    assert!(error.contains("no such device"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_engine_is_named_after_bounded_retries() {
    let api = ApiClient::for_grpc_socket(
        PathBuf::from("/nonexistent/engine.grpc.sock"),
        test_retry(Duration::from_millis(50)),
        PermissionHint::OperatorOnly,
    );
    let error = list(&api, false).await.unwrap_err().to_string();
    assert!(error.contains("/nonexistent/engine.grpc.sock"), "{error}");
    assert!(error.contains("Is the engine running?"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn only_transient_statuses_are_retried() {
    for (code, expected_min_calls, expect_exact) in [
        (Code::Unavailable, 2, false),
        (Code::ResourceExhausted, 2, false),
        (Code::PermissionDenied, 1, true),
    ] {
        let calls = AtomicU32::new(0);
        let result: Result<(), Box<Status>> = invoke_with_policy(
            &test_retry(Duration::from_millis(25)),
            std::path::Path::new("/tmp/engine.grpc.sock"),
            IdempotencyLevel::NoSideEffects,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Err(Status::new(code, "no")) }
            },
        )
        .await;
        assert_eq!(result.unwrap_err().code(), code);
        let count = calls.load(Ordering::SeqCst);
        if expect_exact {
            assert_eq!(count, expected_min_calls, "{code:?}");
        } else {
            assert!(count >= expected_min_calls, "{code:?}: got {count}");
        }
    }
}

#[test]
fn enable_listener_defaults_its_port_and_rejects_zero() {
    let cli = Cli::try_parse_from(["bossctl", "devices", "enable-listener"]).unwrap();
    assert!(matches!(
        cli.command,
        Command::Devices {
            action: DevicesAction::EnableListener { port: DEFAULT_PORT }
        }
    ));
    assert!(Cli::try_parse_from(["bossctl", "devices", "enable-listener", "--port", "0"]).is_err());
}
