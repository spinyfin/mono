//! A throwaway PKI and a loopback service behind real TLS.
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use capture_protocol::v1::capture_service_client::CaptureServiceClient;
use capture_service::jobs::Jobs;
use capture_service::tls::{Security, Trust};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    SanType, date_time_ymd,
};
use tokio::sync::oneshot;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};

pub const ALLOWED: &str = "urn:capture:client:engine-a";
pub const HOST: &str = "capture.test";

pub struct Pki(pub CertifiedIssuer<'static, KeyPair>);

impl Default for Pki {
    fn default() -> Self {
        Self::new()
    }
}

impl Pki {
    pub fn new() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        Self(CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap())
    }

    pub fn leaf(&self, identity: &str, server: bool, expired: bool) -> (String, String) {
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

    pub fn client(&self, identity: &str, expired: bool) -> Identity {
        let (cert, key) = self.leaf(identity, false, expired);
        Identity::from_pem(cert, key)
    }

    pub fn trust(&self, allowed: &[&str]) -> Trust {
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

pub struct Host {
    pub addr: SocketAddr,
    pub security: Security,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Host {
    /// Without `jobs` this is the service of a host with no runner.
    pub async fn start(pki: &Pki, jobs: Option<Arc<Jobs>>) -> Self {
        Self::start_on(pki, jobs, "127.0.0.1:0".parse().unwrap()).await
    }

    /// Rebind the same endpoint after a service restart.
    pub async fn start_on(pki: &Pki, jobs: Option<Arc<Jobs>>, addr: SocketAddr) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let security = Security::new(pki.trust(&[ALLOWED]));
        let service_security = security.clone();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let shutdown = async {
                let _ = stopped.await;
            };
            match jobs {
                Some(jobs) => capture_service::serve_jobs(listener, service_security, jobs, shutdown).await,
                None => capture_service::serve(listener, service_security, shutdown).await,
            }
        });
        Self {
            addr,
            security,
            stop,
            task,
        }
    }

    pub async fn dial(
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
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(10))
            .connect()
            .await?;
        Ok(CaptureServiceClient::new(channel))
    }

    pub async fn stop(self) {
        self.stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
