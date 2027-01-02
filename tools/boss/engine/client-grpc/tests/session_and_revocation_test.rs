use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::session_service::now_epoch_s;
use boss_client_grpc::{ClientServer, EngineHealth, EngineStatus, RunningServer};
use boss_feature_flags::{
    CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, CLIENT_MERGE_WHEN_READY_FLAG, CLIENT_NETWORK_API_FLAG,
    CLIENT_OWNER_QUESTIONS_FLAG, CLIENT_REVIEW_GUIDE_FLAG, CLIENT_WORK_ITEM_DOCUMENT_FLAG, FeatureFlagsStore,
};
use boss_protocol_client::negotiate::{
    ANSWER_OWNER_QUESTIONS_CAPABILITY, MERGE_WHEN_READY_CAPABILITY, OWNER_QUESTIONS_CAPABILITY,
    REVIEW_GUIDE_CAPABILITY, RUNBOOK_STEP_AGENT_CAPABILITY, RUNBOOKS_CAPABILITY, WORK_ITEM_DOCUMENT_CAPABILITY,
};
use boss_protocol_client::v1::{session_service_client::SessionServiceClient, *};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tonic::{
    Code, Request,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _directory: tempfile::TempDir,
    store: ClientAuthStore,
    flags: Arc<FeatureFlagsStore>,
    status: watch::Sender<EngineStatus>,
    server: RunningServer,
    local: SessionServiceClient<Channel>,
    remote: SessionServiceClient<Channel>,
}

impl Fixture {
    async fn start(class: LocalPeerClass) -> Self {
        let (directory, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db).unwrap();
        let mut flag_specs = boss_feature_flags::REGISTRY.clone();
        for entry in boss_work_db::flags::FLAG_DECLARATION.entries {
            flag_specs.push(entry.spec.clone());
            flag_specs.extend(entry.companion.clone());
        }
        let flags = Arc::new(FeatureFlagsStore::with_registries(
            directory.path().join("flags.toml"),
            flag_specs,
            boss_feature_flags::EXPERIMENT_REGISTRY.clone(),
        ));
        let (status, receiver) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let tls = directory.path().join("tls");
        let server = ClientServer::start(
            directory.path().join("engine.grpc.sock"),
            ClientApiConfig::builder()
                .listen("127.0.0.1:0")
                .tls_dir(tls.clone())
                .build(),
            true,
            store.clone(),
            flags.clone(),
            Arc::new(move |_| class),
            receiver,
        )
        .await
        .unwrap();
        let path = server.local_path.clone();
        let local = Endpoint::from_static("http://localhost")
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
            }))
            .await
            .unwrap();
        let ca = std::fs::read(tls.join("ca.pem")).unwrap();
        let remote = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
            .unwrap()
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            _directory: directory,
            store,
            flags,
            status,
            server,
            local: SessionServiceClient::new(local),
            remote: SessionServiceClient::new(remote),
        }
    }

    async fn pair(&mut self) -> RedeemPairingTokenResponse {
        let invite = self.store.create_invite("Phone", now_epoch_s()).unwrap();
        self.remote
            .redeem_pairing_token(RedeemPairingTokenRequest {
                pairing_token: invite.secret.encode(),
                device_name: "Phone".into(),
                client_platform: "ios".into(),
                client_version: "1".into(),
            })
            .await
            .unwrap()
            .into_inner()
    }
}

fn request<T>(value: T, token: Option<&str>) -> Request<T> {
    let mut request = Request::new(value);
    request.metadata_mut().insert("x-boss-wire-epoch", "1".parse().unwrap());
    if let Some(token) = token {
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    request
}

fn handshake() -> HandshakeRequest {
    HandshakeRequest {
        min_wire_epoch: 1,
        max_wire_epoch: 1,
        client_platform: "test".into(),
        client_version: "1".into(),
        client_capabilities: vec![],
    }
}

async fn frame(stream: &mut tonic::Streaming<EngineStatus>) -> Result<Option<EngineStatus>, Box<tonic::Status>> {
    tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("status stream stalled")
        .map_err(Box::new)
}

#[tokio::test]
async fn tls_pairing_authentication_status_updates_and_revocation() {
    let mut fixture = Fixture::start(LocalPeerClass::Operator).await;
    assert_eq!(
        fixture.remote.handshake(handshake()).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    assert_eq!(
        fixture
            .remote
            .redeem_pairing_token(RedeemPairingTokenRequest {
                pairing_token: "bad".into(),
                device_name: "Phone".into(),
                client_platform: "ios".into(),
                client_version: "1".into(),
            })
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let paired = fixture.pair().await;
    let reply = fixture
        .remote
        .handshake(request(handshake(), Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    let Some(handshake_response::Outcome::Accepted(accepted)) = reply.outcome else {
        panic!("paired handshake must be accepted");
    };
    assert_eq!(accepted.wire_epoch, 1);
    assert!(
        accepted
            .server_capabilities
            .contains(&REVIEW_GUIDE_CAPABILITY.to_owned()),
        "default-on review-guide capability must be advertised, got {:?}",
        accepted.server_capabilities
    );
    assert!(
        accepted
            .server_capabilities
            .contains(&MERGE_WHEN_READY_CAPABILITY.to_owned()),
        "default-on merge-when-ready capability must be advertised, got {:?}",
        accepted.server_capabilities
    );
    assert!(
        accepted
            .server_capabilities
            .contains(&OWNER_QUESTIONS_CAPABILITY.to_owned()),
        "default-on owner-questions capability must be advertised, got {:?}",
        accepted.server_capabilities
    );
    assert!(
        accepted
            .server_capabilities
            .contains(&ANSWER_OWNER_QUESTIONS_CAPABILITY.to_owned()),
        "default-on answer-owner-questions capability must be advertised, got {:?}",
        accepted.server_capabilities
    );
    assert!(
        accepted
            .server_capabilities
            .contains(&WORK_ITEM_DOCUMENT_CAPABILITY.to_owned()),
        "default-on work-item-document capability must be advertised, got {:?}",
        accepted.server_capabilities
    );
    assert!(
        accepted.server_capabilities.contains(&RUNBOOKS_CAPABILITY.to_owned()),
        "default-on runbooks/1 capability must be advertised, got {:?}",
        accepted.server_capabilities
    );
    assert!(
        !accepted
            .server_capabilities
            .contains(&RUNBOOK_STEP_AGENT_CAPABILITY.to_owned()),
        "unconfigured step-action executor must omit runbook-step-agent/1, got {:?}",
        accepted.server_capabilities
    );
    fixture.flags.set(CLIENT_REVIEW_GUIDE_FLAG, false).unwrap();
    fixture.flags.set(CLIENT_MERGE_WHEN_READY_FLAG, false).unwrap();
    fixture.flags.set(CLIENT_OWNER_QUESTIONS_FLAG, false).unwrap();
    fixture.flags.set(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, false).unwrap();
    fixture.flags.set(CLIENT_WORK_ITEM_DOCUMENT_FLAG, false).unwrap();
    fixture
        .flags
        .set(boss_work_db::flags::RUNBOOK_SURFACE.name, false)
        .unwrap();
    let disabled = fixture
        .remote
        .handshake(request(handshake(), Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    let Some(handshake_response::Outcome::Accepted(disabled_accepted)) = disabled.outcome else {
        panic!("paired handshake must stay accepted with the kill switch off");
    };
    assert!(
        !disabled_accepted
            .server_capabilities
            .contains(&REVIEW_GUIDE_CAPABILITY.to_owned()),
        "kill switch must omit review-guide/1, got {:?}",
        disabled_accepted.server_capabilities
    );
    assert!(
        !disabled_accepted
            .server_capabilities
            .contains(&MERGE_WHEN_READY_CAPABILITY.to_owned()),
        "kill switch must omit merge-when-ready/1, got {:?}",
        disabled_accepted.server_capabilities
    );
    assert!(
        !disabled_accepted
            .server_capabilities
            .contains(&OWNER_QUESTIONS_CAPABILITY.to_owned()),
        "kill switch must omit owner-questions/1, got {:?}",
        disabled_accepted.server_capabilities
    );
    assert!(
        !disabled_accepted
            .server_capabilities
            .contains(&ANSWER_OWNER_QUESTIONS_CAPABILITY.to_owned()),
        "kill switch must omit answer-owner-questions/1, got {:?}",
        disabled_accepted.server_capabilities
    );
    assert!(
        !disabled_accepted
            .server_capabilities
            .contains(&WORK_ITEM_DOCUMENT_CAPABILITY.to_owned()),
        "kill switch must omit work-item-document/1, got {:?}",
        disabled_accepted.server_capabilities
    );
    assert!(
        !disabled_accepted
            .server_capabilities
            .contains(&RUNBOOKS_CAPABILITY.to_owned()),
        "kill switch must omit runbooks/1, got {:?}",
        disabled_accepted.server_capabilities
    );

    let mut incompatible = handshake();
    incompatible.min_wire_epoch = 2;
    incompatible.max_wire_epoch = 2;
    assert!(matches!(
        fixture
            .remote
            .handshake(request(incompatible, Some(&paired.bearer_token)))
            .await
            .unwrap()
            .into_inner()
            .outcome,
        Some(handshake_response::Outcome::Rejected(_))
    ));
    let devices = fixture
        .remote
        .list_paired_devices(request(ListPairedDevicesRequest {}, Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(devices.devices[0].device_id, paired.device_id);
    assert!(devices.devices[0].last_seen_at_ms.is_some());
    let mut stream = fixture
        .remote
        .watch_engine_status(request(WatchEngineStatusRequest {}, Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    assert!(!frame(&mut stream).await.unwrap().unwrap().dispatch_paused);
    fixture.status.send_modify(|status| {
        status.dispatch_paused = true;
        status.products.push(ProductSummary {
            product_id: "product".into(),
            name: "Project".into(),
        });
    });
    let update = frame(&mut stream).await.unwrap().unwrap();
    assert!(update.dispatch_paused);
    assert_eq!(update.products[0].name, "Project");
    fixture
        .local
        .revoke_paired_device(request(
            RevokePairedDeviceRequest {
                device_id: paired.device_id.clone(),
            },
            None,
        ))
        .await
        .unwrap();
    assert_eq!(frame(&mut stream).await.unwrap_err().code(), Code::Unauthenticated);
    assert_eq!(
        fixture
            .remote
            .handshake(request(handshake(), Some(&paired.bearer_token)))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn kill_switch_closes_remote_streams_and_preserves_local_service() {
    let mut fixture = Fixture::start(LocalPeerClass::Operator).await;
    let paired = fixture.pair().await;
    let mut remote = fixture
        .remote
        .watch_engine_status(request(WatchEngineStatusRequest {}, Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    let mut local = fixture
        .local
        .watch_engine_status(request(WatchEngineStatusRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    frame(&mut remote).await.unwrap().unwrap();
    frame(&mut local).await.unwrap().unwrap();
    fixture.flags.set(CLIENT_NETWORK_API_FLAG, false).unwrap();
    assert_eq!(frame(&mut remote).await.unwrap_err().code(), Code::Unavailable);
    assert_eq!(
        fixture
            .remote
            .handshake(request(handshake(), Some(&paired.bearer_token)))
            .await
            .unwrap_err()
            .code(),
        Code::Unavailable
    );
    assert!(fixture.local.handshake(handshake()).await.is_ok());
    fixture.status.send_modify(|status| status.dispatch_paused = true);
    assert!(frame(&mut local).await.unwrap().unwrap().dispatch_paused);
    // New TCP connections are dropped before even starting TLS.
    let mut socket = tokio::net::TcpStream::connect(fixture.server.remote_address.unwrap())
        .await
        .unwrap();
    use tokio::io::AsyncReadExt;
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), socket.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    fixture.flags.set(CLIENT_NETWORK_API_FLAG, true).unwrap();
    assert!(
        fixture
            .remote
            .handshake(request(handshake(), Some(&paired.bearer_token)))
            .await
            .is_ok()
    );
    drop(local);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn workers_cannot_use_unix_socket_even_with_a_paired_token() {
    let mut fixture = Fixture::start(LocalPeerClass::Worker).await;
    let paired = fixture.pair().await;
    assert_eq!(
        fixture
            .local
            .handshake(request(handshake(), Some(&paired.bearer_token)))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn off_on_transition_still_terminates_existing_streams() {
    let mut fixture = Fixture::start(LocalPeerClass::Operator).await;
    let paired = fixture.pair().await;
    let mut stream = fixture
        .remote
        .watch_engine_status(request(WatchEngineStatusRequest {}, Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    frame(&mut stream).await.unwrap().unwrap();
    // Both synchronous writes run before this current-thread runtime can poll the stream.
    fixture.flags.set(CLIENT_NETWORK_API_FLAG, false).unwrap();
    fixture.flags.set(CLIENT_NETWORK_API_FLAG, true).unwrap();
    assert_eq!(frame(&mut stream).await.unwrap_err().code(), Code::Unavailable);
    assert!(
        fixture
            .remote
            .handshake(request(handshake(), Some(&paired.bearer_token)))
            .await
            .is_ok()
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn unix_credentials_epoch_checks_and_invite_replay() {
    let mut fixture = Fixture::start(LocalPeerClass::Operator).await;
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&fixture.server.local_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fixture
            .local
            .list_paired_devices(ListPairedDevicesRequest {})
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    let invite = fixture.store.create_invite("Phone", now_epoch_s()).unwrap();
    let redemption = RedeemPairingTokenRequest {
        pairing_token: invite.secret.encode(),
        device_name: "Phone".into(),
        client_platform: "ios".into(),
        client_version: "1".into(),
    };
    assert_eq!(
        fixture
            .local
            .redeem_pairing_token(redemption.clone())
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    fixture.remote.redeem_pairing_token(redemption.clone()).await.unwrap();
    assert_eq!(
        fixture
            .remote
            .redeem_pairing_token(redemption)
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn refuses_non_tailnet_bind_and_does_not_replace_live_sockets() {
    use std::os::unix::fs::PermissionsExt;
    let (directory, db) = boss_work_db::test_support::open_db();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = ClientAuthStore::open(db).unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(directory.path().join("flags.toml")));
    let (_status, receiver) = watch::channel(EngineStatus::default());
    let path = directory.path().join("engine.grpc.sock");
    for listen in ["0.0.0.0:9443", "[::]:9443", "192.168.1.1:9443", "127.0.0.1:9443"] {
        let error = match ClientServer::start(
            path.clone(),
            ClientApiConfig::builder()
                .listen(listen)
                .tls_dir(directory.path().join("tls"))
                .build(),
            false,
            store.clone(),
            flags.clone(),
            Arc::new(|_| LocalPeerClass::Operator),
            receiver.clone(),
        )
        .await
        {
            Ok(_) => panic!("expected {listen} to be rejected"),
            Err(error) => error,
        };
        assert!(
            format!("{error:#}").contains("outside Tailscale ranges"),
            "unexpected error for {listen}: {error:#}"
        );
        assert!(!path.exists());
    }
    let live = tokio::net::UnixListener::bind(&path).unwrap();
    let error = match ClientServer::start(
        path.clone(),
        ClientApiConfig::default(),
        true,
        store,
        flags,
        Arc::new(|_| LocalPeerClass::Operator),
        receiver,
    )
    .await
    {
        Ok(_) => panic!("expected live socket collision to fail"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains("already has a live listener"),
        "unexpected live-socket error: {error:#}"
    );
    let _connected = tokio::net::UnixStream::connect(&path).await.unwrap();
    live.accept().await.unwrap();
}

#[tokio::test]
async fn tightens_owner_owned_state_dir_for_production_start() {
    use std::os::unix::fs::PermissionsExt;
    let (directory, db) = boss_work_db::test_support::open_db();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let store = ClientAuthStore::open(db).unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(directory.path().join("flags.toml")));
    let (_status, receiver) = watch::channel(EngineStatus {
        health: EngineHealth::Healthy as i32,
        engine_version: "test-engine".into(),
        ..Default::default()
    });
    let server = ClientServer::start(
        directory.path().join("engine.grpc.sock"),
        ClientApiConfig::default(),
        false,
        store,
        flags,
        Arc::new(|_| LocalPeerClass::Operator),
        receiver,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    server.shutdown().await;
}

#[tokio::test]
async fn remote_setup_failure_and_flag_off_keep_local_serving() {
    let (directory, db) = boss_work_db::test_support::open_db();
    let store = ClientAuthStore::open(db).unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(directory.path().join("flags.toml")));
    let (_status, receiver) = watch::channel(EngineStatus {
        health: EngineHealth::Healthy as i32,
        engine_version: "test-engine".into(),
        ..Default::default()
    });

    // Missing TLS override files fail remote setup, but local Unix socket still serves.
    let server = ClientServer::start(
        directory.path().join("engine-bad-tls.grpc.sock"),
        ClientApiConfig::builder()
            .listen("127.0.0.1:0")
            .tls_cert(directory.path().join("missing.crt"))
            .tls_key(directory.path().join("missing.key"))
            .build(),
        true,
        store.clone(),
        flags.clone(),
        Arc::new(|_| LocalPeerClass::Operator),
        receiver.clone(),
    )
    .await
    .unwrap();
    assert!(server.remote_address.is_none());
    let path = server.local_path.clone();
    let channel = Endpoint::from_static("http://localhost")
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
        }))
        .await
        .unwrap();
    let mut local = SessionServiceClient::new(channel);
    let response = local.handshake(handshake()).await.unwrap().into_inner();
    assert!(matches!(
        response.outcome,
        Some(handshake_response::Outcome::Accepted(_))
    ));
    server.shutdown().await;

    // Starting with client_network_api disabled skips remote setup until re-enabled.
    flags.set(CLIENT_NETWORK_API_FLAG, false).unwrap();
    let server = ClientServer::start(
        directory.path().join("engine-flag-off.grpc.sock"),
        ClientApiConfig::builder()
            .listen("127.0.0.1:0")
            .tls_cert(directory.path().join("missing.crt"))
            .tls_key(directory.path().join("missing.key"))
            .build(),
        true,
        store,
        flags,
        Arc::new(|_| LocalPeerClass::Operator),
        receiver,
    )
    .await
    .unwrap();
    assert!(server.remote_address.is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn rejected_handshake_does_not_store_client_version() {
    let mut fixture = Fixture::start(LocalPeerClass::Operator).await;
    let paired = fixture.pair().await;
    let incompatible = HandshakeRequest {
        min_wire_epoch: 99,
        max_wire_epoch: 100,
        client_version: "incompatible-unvalidated-version".into(),
        ..handshake()
    };
    let response = fixture
        .remote
        .handshake(request(incompatible, Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(
        response.outcome,
        Some(handshake_response::Outcome::Rejected(_))
    ));
    let devices = fixture
        .local
        .list_paired_devices(request(ListPairedDevicesRequest {}, None))
        .await
        .unwrap()
        .into_inner()
        .devices;
    let device = devices.into_iter().find(|d| d.device_id == paired.device_id).unwrap();
    assert_eq!(device.last_client_version, "1");
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn a_local_operator_invite_pairs_a_device_over_the_bound_listener() {
    let mut fixture = Fixture::start(LocalPeerClass::Operator).await;
    let invite = fixture
        .local
        .create_pairing_invite(request(CreatePairingInviteRequest { name: "Phone".into() }, None))
        .await
        .unwrap()
        .into_inner();
    let uri = boss_client_auth::PairingUri::decode(&invite.pairing_uri).unwrap();
    assert_eq!(uri.endpoint, fixture.server.remote_address.unwrap().to_string());
    assert!(uri.ca_der.is_some());
    assert!(invite.expires_at_ms > u64::try_from(now_epoch_s()).unwrap() * 1000);
    let paired = fixture
        .remote
        .redeem_pairing_token(RedeemPairingTokenRequest {
            pairing_token: uri.invite_secret.encode(),
            device_name: "Phone".into(),
            client_platform: "ios".into(),
            client_version: "1".into(),
        })
        .await
        .unwrap()
        .into_inner();

    // A paired device cannot enroll further devices.
    let error = fixture
        .remote
        .create_pairing_invite(request(
            CreatePairingInviteRequest { name: "Another".into() },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);

    let error = fixture
        .local
        .create_pairing_invite(request(CreatePairingInviteRequest { name: " ".into() }, None))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);

    fixture.flags.set(CLIENT_NETWORK_API_FLAG, false).unwrap();
    let error = fixture
        .local
        .create_pairing_invite(request(CreatePairingInviteRequest { name: "Phone".into() }, None))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn a_coordinator_cannot_create_invites() {
    let mut fixture = Fixture::start(LocalPeerClass::Coordinator).await;
    let error = fixture
        .local
        .create_pairing_invite(request(CreatePairingInviteRequest { name: "Phone".into() }, None))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    fixture.server.shutdown().await;
}
