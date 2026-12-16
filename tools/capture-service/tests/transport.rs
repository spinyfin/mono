//! Real loopback TLS and HTTP/2; no mocked certificate or request extensions.
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::time::Duration;

use capture_protocol::v1::{self, capture_service_client::CaptureServiceClient};
use capture_service::tls::{Security, Trust};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    SanType, date_time_ymd,
};
use tokio::sync::oneshot;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::{Code, Status};

const ALLOWED: &str = "urn:capture:client:engine-a";
const HOST: &str = "capture.test";

struct Pki(CertifiedIssuer<'static, KeyPair>);

impl Pki {
    fn new() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        Self(CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap())
    }

    fn leaf(&self, identity: &str, server: bool, expired: bool) -> (String, String) {
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![if server {
            SanType::DnsName(identity.try_into().unwrap())
        } else {
            SanType::URI(identity.try_into().unwrap())
        }];
        params.extended_key_usages = vec![if server {
            ExtendedKeyUsagePurpose::ServerAuth
        } else {
            ExtendedKeyUsagePurpose::ClientAuth
        }];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        if expired {
            params.not_before = date_time_ymd(2000, 1, 1);
            params.not_after = date_time_ymd(2001, 1, 1);
        }
        let key = KeyPair::generate().unwrap();
        (params.signed_by(&key, &self.0).unwrap().pem(), key.serialize_pem())
    }

    fn client(&self, identity: &str, expired: bool) -> Identity {
        let (cert, key) = self.leaf(identity, false, expired);
        Identity::from_pem(cert, key)
    }

    fn trust(&self, allowed: &[&str]) -> Trust {
        let (cert, key) = self.leaf(HOST, true, false);
        Trust::from_pem(
            cert.as_bytes(),
            key.as_bytes(),
            self.0.pem().as_bytes(),
            HOST,
            allowed.iter().map(|s| (*s).into()).collect(),
        )
        .unwrap()
    }
}

struct Host {
    addr: SocketAddr,
    security: Security,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Host {
    async fn start(pki: &Pki) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let security = Security::new(pki.trust(&[ALLOWED]));
        let service_security = security.clone();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(capture_service::serve(listener, service_security, async {
            let _ = stopped.await;
        }));
        Self {
            addr,
            security,
            stop,
            task,
        }
    }

    async fn dial(
        &self,
        ca: &Pki,
        identity: Option<Identity>,
        name: &str,
    ) -> Result<CaptureServiceClient<Channel>, tonic::transport::Error> {
        let mut tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(ca.0.pem()))
            .domain_name(name);
        if let Some(identity) = identity {
            tls = tls.identity(identity);
        }
        let channel = Endpoint::from_shared(format!("https://{}", self.addr))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .timeout(Duration::from_secs(3))
            .connect_timeout(Duration::from_secs(3))
            .connect()
            .await?;
        Ok(CaptureServiceClient::new(channel))
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn job_codes(client: &mut CaptureServiceClient<Channel>) -> Vec<Status> {
    vec![
        client
            .upload_source(tokio_stream::iter([v1::SourceChunk::default()]))
            .await
            .unwrap_err(),
        client.submit_job(v1::SubmitJobRequest::default()).await.unwrap_err(),
        client.get_job(v1::JobReference::default()).await.unwrap_err(),
        client.watch_job(v1::WatchJobRequest::default()).await.unwrap_err(),
        client
            .read_artifact(v1::ReadArtifactRequest::default())
            .await
            .unwrap_err(),
        client.cancel_job(v1::JobReference::default()).await.unwrap_err(),
    ]
}

#[tokio::test]
async fn authenticated_health_negotiates_and_all_jobs_are_explicitly_unavailable() {
    let pki = Pki::new();
    let host = Host::start(&pki).await;
    let mut client = host.dial(&pki, Some(pki.client(ALLOWED, false)), HOST).await.unwrap();
    let health = client
        .health(v1::HealthRequest {
            plan_versions: vec![1],
            required_capabilities: vec!["plan-validation/1".into()],
        })
        .await
        .unwrap()
        .into_inner();
    assert!(health.compatible);
    assert!(!health.ready);
    assert!(!health.service_version.is_empty());
    assert_eq!(health.slot(), v1::SlotState::Unavailable);
    assert_eq!(health.unavailable_reason, capture_service::RUNNER_UNAVAILABLE);
    assert!(health.render_profile.is_none());
    let limits = health.limits.unwrap();
    assert_eq!(limits.upload_bytes, 0);
    assert_eq!(limits.images, 0);
    assert!(limits.plan_bytes > 0);
    for request in [
        v1::HealthRequest {
            plan_versions: vec![2],
            ..Default::default()
        },
        v1::HealthRequest {
            required_capabilities: vec!["window-capture/1".into()],
            ..Default::default()
        },
    ] {
        assert!(!client.health(request).await.unwrap().into_inner().compatible);
    }
    for status in job_codes(&mut client).await {
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), capture_service::RUNNER_UNAVAILABLE);
    }
    drop(client);
    host.stop().await;
}

#[tokio::test]
async fn tls_refuses_missing_expired_wrong_authority_and_wrong_server_name() {
    let pki = Pki::new();
    let rogue = Pki::new();
    let host = Host::start(&pki).await;
    for (ca, identity, name) in [
        (&pki, None, HOST),
        (&pki, Some(pki.client(ALLOWED, true)), HOST),
        (&pki, Some(rogue.client(ALLOWED, false)), HOST),
        (&rogue, Some(pki.client(ALLOWED, false)), HOST),
        (&pki, Some(pki.client(ALLOWED, false)), "another-host.test"),
    ] {
        // TLS 1.3 may deliver the server's handshake rejection on the first RPC.
        if let Ok(mut client) = host.dial(ca, identity, name).await {
            assert!(client.health(v1::HealthRequest::default()).await.is_err());
        }
    }
    // Bad handshakes must not take down the accept loop.
    let mut valid = host.dial(&pki, Some(pki.client(ALLOWED, false)), HOST).await.unwrap();
    valid.health(v1::HealthRequest::default()).await.unwrap();
    drop(valid);
    host.stop().await;
}

#[tokio::test]
async fn role_and_allowlist_apply_to_health_and_every_job_rpc() {
    let pki = Pki::new();
    let host = Host::start(&pki).await;
    for identity in ["urn:capture:client:other", "urn:unrelated:engine-a"] {
        let mut client = host.dial(&pki, Some(pki.client(identity, false)), HOST).await.unwrap();
        assert_eq!(
            client.health(v1::HealthRequest::default()).await.unwrap_err().code(),
            Code::PermissionDenied
        );
        for status in job_codes(&mut client).await {
            assert_eq!(status.code(), Code::PermissionDenied);
        }
    }
    host.stop().await;
}

#[tokio::test]
async fn policy_and_trust_rotation_recheck_existing_channels() {
    let pki = Pki::new();
    let replacement = Pki::new();
    let host = Host::start(&pki).await;
    let mut client = host.dial(&pki, Some(pki.client(ALLOWED, false)), HOST).await.unwrap();
    client.health(v1::HealthRequest::default()).await.unwrap();
    host.security.reload(pki.trust(&[]));
    assert_eq!(
        client.health(v1::HealthRequest::default()).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    host.security.reload(pki.trust(&[ALLOWED]));
    client.health(v1::HealthRequest::default()).await.unwrap();
    host.security.reload(replacement.trust(&[ALLOWED]));
    assert_eq!(
        client.health(v1::HealthRequest::default()).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let mut rotated = host
        .dial(&replacement, Some(replacement.client(ALLOWED, false)), HOST)
        .await
        .unwrap();
    rotated.health(v1::HealthRequest::default()).await.unwrap();
    drop(client);
    drop(rotated);
    host.stop().await;
}

#[test]
fn server_configuration_refuses_wrong_name_expiry_and_non_capture_policy() {
    let pki = Pki::new();
    for (name, expired, allowed) in [
        ("wrong.test", false, BTreeSet::new()),
        (HOST, true, BTreeSet::new()),
        (HOST, false, BTreeSet::from(["urn:other:client".into()])),
    ] {
        let (cert, key) = pki.leaf(name, true, expired);
        assert!(Trust::from_pem(cert.as_bytes(), key.as_bytes(), pki.0.pem().as_bytes(), HOST, allowed).is_err());
    }
}
